//! ADR-0095 part 2: the `llm` typed-connector's real dispatch.
//!
//! Resolves + validates the D2 connector record (`kind:"llm"`, a registered
//! `provider`, exactly one `secretRefs` entry with NO `splice`), builds the
//! `anthropic-messages/v1` wire request (`https://github.com/restact/restact/blob/main/registries/llm-providers.md`),
//! and sends it THROUGH THE SAME [`crate::egress`] machinery
//! [`crate::RouteContext::mediated_call`] uses — the D4 credential splice, the
//! D5 send (resolver/pinning/TLS/redirect refusal), the D6 bounds, the D7.1
//! response scrub — never a second HTTP path. The caller
//! (`llm::Host::complete`, `wasm_exec.rs`) has already cleared D7's isolation
//! refusal and D4's function-purity refusal before this is ever reached, and
//! owns the D3 per-invocation-tree call counter.
//!
//! ## The budget plane (ADR-0095 D6)
//!
//! Every call reserves against and reconciles to the connector's `budget`
//! root — [`budget::resolve_budget`] (reads `budget`/B1's owner-equality over
//! the connector's own `$owner`), then [`budget::reserve`] right after the
//! quota/in-flight checks (which stay UNCHARGED against the budget — routine,
//! expected refusals that must never open a reservation), and
//! [`budget::reconcile`] once, in [`complete`], after the response parse — so
//! a Tier-2 reconciliation sees the parsed usage block.
//!
//! **A pre-send failure RELEASES, never bills.**
//! Everything between `reserve` and `egress::send` — D4's secret resolution
//! is the only fallible step left there, everything else is checked before
//! `reserve` — runs BEFORE `plane_out` is ever set. Such a failure calls
//! [`budget::release`] itself (a compensating, guarded totals write plus a
//! terminal `released` row) rather than leaving the reservation open for
//! D6 step 4's fold to rediscover minutes later; `dispatch` only sets
//! `plane_out` immediately before the send, so `complete`'s post-parse
//! reconcile runs ONLY for a call that actually reached the network — a
//! post-send failure (timeout, upstream error, scrub failure) still
//! reconciles at the estimate, conservative, never zero, exactly as a crash
//! between `reserve` and `reconcile` would. `dispatch` threads the opened
//! reservation back to `complete` through the `plane_out` out-parameter
//! rather than restructuring every one of its own early returns.
//!
//! ## Seams left for later tasks
//!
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
//!   `url_path_under`'s CONTAINMENT machinery does not apply. The one
//!   entry's own SHAPE is validated (a re-review corrected this
//!   paragraph, which had three false claims): at CALL time, inside
//!   `validate_llm_record` (`dispatch`'s own caller), never at deploy — a
//!   connector's `pathPrefixes` can change after deploy, so a deploy-time
//!   check would not catch a later edit; with the LOCAL, narrower
//!   `llm_path_prefix_ok` (M-9(a) fix round 1), deliberately never
//!   `egress::request_path_ok` — see that function's own call-site comment
//!   for why (`request_path_ok`'s segment rules are audited for two-sided
//!   CONTAINMENT, never for splice-ahead-of-a-fixed-path safety); checking
//!   only `/`-rooted, no `?`, no `#`, no control byte — **no `.`/`..`
//!   segment rule at all**, so a prefix of `/x/../..` is accepted (not a
//!   hole: the value is owner-authored, naming a path under the owner's own
//!   declared `destination`, so it grants nothing the owner could not reach
//!   by writing the prefix directly) — refusing with
//!   `egress-connector-invalid`.
//! - **Discovery** (the `llm-connector` token, `networkAccess: "outbound"`)
//!   is advertised by the host (`discovery.rs`) whenever the connector is available.

use std::time::Duration;

use serde_json::{json, Value};

use crate::auth::Principal;
use crate::budget;
use crate::egress::{self, EgressConfig, EgressError, MediatedResponse, Prepared, Scrubber, SplicedRequest};
use crate::http_verb::webhook::account::CostAccount;
use crate::wasm_exec::{ExecCtx, InvokeError};

/// D8's error shape (`code` + `detail`, mapped to an HTTP status through the
/// host's ONE code→status table) is exactly [`egress::EgressError`]'s — the
/// typed connector reuses it rather than duplicating the shape.
pub(crate) type LlmError = EgressError;

// ---------------------------------------------------------------------------
// D8 — this module's own codes, beyond ADR-0094 D9's table (reused directly
// where they apply: `egress::EGRESS_DENIED`, `EGRESS_CONNECTOR_INVALID`,
// `EGRESS_CONNECTOR_UNGOVERNED`, `EGRESS_NOT_ALLOWED`,
// `EGRESS_BLOCKED_ADDRESS`, `EGRESS_REDIRECT_REFUSED`,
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
/// `budget-exhausted` — is entirely the budget plane's; this code exists so an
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

/// The fold horizon (ADR-0095 D6 step 4), as a multiplier of the call's own
/// wall budget. The rationale is in `spec/decisions/0095-typed-connectors-llm.md`
/// D6 step 1, and only there, so the two cannot drift apart.
const FOLD_HORIZON_WALL_MULTIPLIER: u128 = 3;

/// the LLM Providers registry — the one row this host implements.
const ANTHROPIC_MESSAGES_V1: &str = "anthropic-messages/v1";
const ANTHROPIC_VERSION_HEADER: &str = "anthropic-version";
const ANTHROPIC_VERSION: &str = "2023-06-01";
const ANTHROPIC_CREDENTIAL_HEADER: &str = "x-api-key";
const ANTHROPIC_PATH: &str = "/v1/messages";

/// the LLM Providers registry's own row set (fix round 1, I-3). A
/// `provider` value outside this list is UNREGISTERED (`egress-connector-
/// invalid`); one inside it that this host has no adapter for is
/// `llm-provider-unsupported`. Exactly one row today.
pub(crate) const REGISTERED_PROVIDERS: &[&str] = &[ANTHROPIC_MESSAGES_V1];

/// One message turn (D3). `role` is `"user"` or `"assistant"`; the host refuses any other value
/// as `invalid-input` before a request is built.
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

/// D3/D5's usage record — `meter_tier`/`estimated_usd_micros` are the
/// RECONCILED figures, set by `complete` once `budget::reconcile`
/// has run, never by `parse_anthropic_response` itself.
#[derive(Debug, Clone, Default)]
pub(crate) struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub estimated_usd_micros: Option<u64>,
    pub meter_tier: u8,
    /// Rust-internal only — NOT part of the WIT `usage` record (the wasm
    /// binding, `wasm_exec.rs`, cherry-picks the five fields above and never
    /// reads this one). Whether the provider's response carried a `usage`
    /// object AT ALL, as opposed to one whose fields were all zero — the
    /// distinction `complete`'s reconcile classification needs to tell
    /// [`crate::budget::ReconcileOutcome::Tier2NoUsage`] apart from a
    /// genuinely-zero-token [`crate::budget::ReconcileOutcome::Tier2`].
    pub has_usage_block: bool,
}

/// The result of one completion (D3). `text` is opaque untrusted data to
/// everything downstream (D3) — this module never interprets it either.
#[derive(Debug, Clone)]
pub(crate) struct CompletionResponse {
    pub text: String,
    /// A non-text block of the provider's response was left out of `text`.
    pub dropped_content: bool,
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
#[cfg(test)]
pub(crate) fn complete(
    ctx: &ExecCtx,
    principal: &Principal,
    billed_principal: &Principal,
    verb: &str,
    req: CompletionRequest,
) -> Result<CompletionResponse, LlmError> {
    complete_for(
        ctx,
        principal,
        billed_principal,
        &CostAccount::principal(billed_principal.label()),
        verb,
        req,
        None,
        None,
    )
}

/// [`complete`] with the tree's cost account, which pays the call's egress tallies; the budget
/// reservation stays with the billed principal. `deadline` is the calling frame's wall-clock deadline;
/// the provider timeout is cut to what is left of it when the request goes out, so a call running at the wall ends
/// within about a tick. `scope` is the write scope when it binds the calling frame: the call is then refused unless
/// the scoping caller owns the connector (ADR-0187).
#[allow(clippy::too_many_arguments)]
pub(crate) fn complete_for(
    ctx: &ExecCtx,
    principal: &Principal,
    billed_principal: &Principal,
    account: &CostAccount,
    verb: &str,
    req: CompletionRequest,
    deadline: Option<std::time::Instant>,
    scope: Option<&crate::write_scope::TreeWriteScope>,
) -> Result<CompletionResponse, LlmError> {
    let cfg = match ctx.egress_config() {
        Some(cfg) => cfg.clone(),
        None => {
            return Err(EgressError::new(
                "unsupported-feature",
                "the llm typed connector requires the mediated-egress feature \
                 (RESTACT_EGRESS_ALLOW) to be configured on this host"
                    .to_string(),
            ))
        }
    };
    let requested_model = req.model.clone();
    let mut out = DispatchOut::default();
    let outcome = dispatch(ctx, &cfg, principal, billed_principal, account, verb, &req, deadline, scope, &mut out);
    let DispatchOut { plane, provider, reserved, meter_tier } = out;
    // D9: audit + meter EVERY exit — mirroring `egress::dispatch`'s own I6
    // discipline (every gate audits/meters through the same two calls, even a
    // refusal before any `Prepared` exists).
    meter(ctx, account, &outcome);
    let sent = audit_result(&outcome);
    crate::telemetry::facade::record_llm_call(provider, crate::telemetry::facade::egress_outcome(&outcome));
    let mut result = outcome.and_then(|resp| parse_anthropic_response(resp, requested_model.as_deref()));
    let mut metered = AuditMeter { tier: meter_tier, ..Default::default() };
    if let Ok(CompletionResponse { usage, .. }) = &result {
        metered.tokens =
            usage.has_usage_block.then_some((usage.input_tokens, usage.output_tokens, usage.cache_read_tokens));
    }
    // ADR-0095 D6: reconcile the reservation `dispatch`
    // opened, if any — see the module doc's budget-plane note for why this
    // runs exactly once, here, after the parse.
    let settled = plane.map(|plane| {
        let outcome_for_row = match &mut result {
            Ok(resp) => {
                let (ro, estimated_usd_micros) = reconcile_outcome(&plane, &resp.usage);
                resp.usage.meter_tier = plane.meter_tier;
                resp.usage.estimated_usd_micros = estimated_usd_micros;
                ro
            }
            // A post-send failure (upstream error, truncated, bad JSON) bills
            // the estimate, conservative, never zero (D6 point 3).
            Err(_) => budget::ReconcileOutcome::Failed,
        };
        metered.cost = audited_cost(&plane, &outcome_for_row);
        (plane, outcome_for_row)
    });
    // Written before the ledger update, whose store writes may wait: a process killed there still leaves the line.
    audit(
        &req.connector,
        principal,
        billed_principal,
        requested_model.as_deref(),
        reserved.as_ref().map(|(b, s)| (b.as_str(), *s)),
        sent,
        &metered,
    );
    if let Some((plane, outcome_for_row)) = settled {
        // Best-effort: a reconcile failure (unavailable on its own CAS) must
        // never mask the call's own real result — an unreconciled
        // reservation is exactly what D6 step 4's fold exists to recover.
        let _ = budget::reconcile(
            ctx,
            &plane.budget,
            plane.reservation,
            outcome_for_row,
            plane.wall_budget,
            budget::system_now_ms(),
            plane.fold_after_ms,
        );
    }
    if let Ok(resp) = &result {
        crate::telemetry::facade::record_llm_tokens(
            provider,
            crate::telemetry::facade::EgressOutcome::Ok,
            "in",
            resp.usage.input_tokens,
        );
        crate::telemetry::facade::record_llm_tokens(
            provider,
            crate::telemetry::facade::EgressOutcome::Ok,
            "out",
            resp.usage.output_tokens,
        );
    }
    result
}

/// What `dispatch` threads back to [`complete`]'s post-parse reconcile —
/// `None` whenever no reservation was ever opened (every refusal before, or
/// AT, `resolve_budget`/`reserve` themselves).
struct BudgetPlane {
    budget: budget::BudgetRef,
    reservation: budget::Reservation,
    wall_budget: Duration,
    /// Fix round 4 (r-4): threaded through to `budget::reconcile` so
    /// its own `foldedReservations` prune (every totals-CAS writer prunes,
    /// not just `reserve`'s fold pass) uses the SAME horizon `reserve`
    /// itself used to open this reservation.
    fold_after_ms: u128,
    meter_tier: u8,
    estimate_usd_micros: u128,
    pricing: Option<Pricing>,
}

/// Classify this call's [`budget::ReconcileOutcome`] from its OWN tier and
/// the parsed response's usage block, and the `estimated_usd_micros` figure
/// [`complete`] stamps onto the returned [`Usage`] — the SAME figure either
/// way, computed once (never two independently-drifting numbers).
fn reconcile_outcome(plane: &BudgetPlane, usage: &Usage) -> (budget::ReconcileOutcome, Option<u64>) {
    match plane.meter_tier {
        0 => (budget::ReconcileOutcome::Tier0, None),
        1 => (budget::ReconcileOutcome::Tier1, u64::try_from(plane.estimate_usd_micros).ok()),
        _ => {
            if !usage.has_usage_block {
                (budget::ReconcileOutcome::Tier2NoUsage, u64::try_from(plane.estimate_usd_micros).ok())
            } else {
                let usd_micros = plane
                    .pricing
                    .as_ref()
                    .map(|p| {
                        budget::tier2_usd_micros(
                            usage.input_tokens,
                            usage.output_tokens,
                            usage.cache_read_tokens,
                            p.input_per_mtok,
                            p.output_per_mtok,
                            p.cache_read_per_mtok,
                        )
                    })
                    // `pricing` is required (and parsed) at tier 2 by
                    // `validate_llm_record`; this arm is unreachable in
                    // practice — the fallback is the conservative estimate,
                    // never a panic (the host's own zero-panic rule).
                    .unwrap_or(plane.estimate_usd_micros);
                (
                    budget::ReconcileOutcome::Tier2 {
                        input_tokens: usage.input_tokens,
                        output_tokens: usage.output_tokens,
                        cache_read_tokens: usage.cache_read_tokens,
                        usd_micros,
                    },
                    u64::try_from(usd_micros).ok(),
                )
            }
        }
    }
}

/// The cost the audit line reports, with whether it is an estimate: the figure sent to the ledger, whose own write may
/// still fail. `None` at tier 0, which tracks no cost.
fn audited_cost(plane: &BudgetPlane, outcome: &budget::ReconcileOutcome) -> Option<(u128, bool)> {
    match outcome {
        _ if plane.meter_tier == 0 => None,
        budget::ReconcileOutcome::Tier2 { usd_micros, .. } => Some((*usd_micros, false)),
        _ => Some((plane.estimate_usd_micros, true)),
    }
}

/// Map a `budget.rs` refusal to this module's error shape (D8): a
/// plain string-VALUE match onto the SAME `&'static str` constants
/// `budget.rs` itself builds `InvokeError::Refused{code, ..}` from —
/// `EgressError::new` needs a `&'static str`, and `InvokeError::Refused`'s
/// `code` is an owned `String`, so the match recovers the `'static` constant
/// rather than trying to leak the owned one. Every OTHER `InvokeError`
/// variant is a should-never-happen host fault (a reserved-name collision, a
/// store I/O error surfacing through `write_host_row`) — refused
/// rather than `unwrap`/`panic`ed (the host's own zero-panic-on-request-paths
/// rule), as `internal` (500), or `unavailable` (503) when the store or backend failed.
fn budget_err(e: InvokeError) -> LlmError {
    match e {
        InvokeError::Refused { code, detail } => {
            let static_code: &'static str = match code.as_str() {
                budget::BUDGET_UNCONFIGURED => budget::BUDGET_UNCONFIGURED,
                budget::BUDGET_UNGOVERNED => budget::BUDGET_UNGOVERNED,
                budget::BUDGET_EXHAUSTED => budget::BUDGET_EXHAUSTED,
                "unavailable" => "unavailable",
                _ => "internal",
            };
            EgressError::new(static_code, detail)
        }
        InvokeError::Unavailable(m) => EgressError::new("unavailable", m),
        other => EgressError::new("internal", format!("the budget plane faulted unexpectedly: {other:?}")),
    }
}

/// D2's `pricing` member: per-million-token USD micros (decimal-integer
/// strings), required when `meterTier` is `"2"` — the connector owner's own
/// statement of the counterparty's price list, used for D5's Tier-2
/// reconciliation (`budget::tier2_usd_micros`).
#[derive(Debug, Clone)]
pub(crate) struct Pricing {
    pub(crate) input_per_mtok: u128,
    pub(crate) output_per_mtok: u128,
    pub(crate) cache_read_per_mtok: u128,
}

/// The validated pieces of a D2 `llm` connector record this module reads —
/// deliberately NOT `purity` (D4's caller-side rule reads it, not this
/// module) and NOT the connector's own `limits` override (see the module
/// doc's seam note). `budget`/`meterTier`/`pricing`/`estimateUsdMicrosPerCall`
/// belong to the budget plane: read here by NAME only (this module never validates a
/// budget ROOT — that is entirely `budget::resolve_budget`'s, over the
/// connector's own `$owner`, which `dispatch` reads separately).
struct LlmConnectorRecord {
    /// The registered provider row the record names (a `REGISTERED_PROVIDERS` entry).
    provider: &'static str,
    destination: egress::Destination,
    secret_ref: String,
    models_default: Option<String>,
    models_allowed: Option<Vec<String>>,
    path_prefix: String,
    /// The connector's own `budget` member, unvalidated beyond "present and
    /// non-empty after trimming" (`resolve_budget` does the rest, including
    /// `budget-unconfigured` when this is `None`).
    budget: Option<String>,
    /// D5's ladder rung: `"0"`/`"1"`/`"2"`; absent ⇒ `0`.
    meter_tier: u8,
    /// D5/D6's conservative per-call reservation; required (and parsed) when
    /// `meter_tier >= 1`.
    estimate_usd_micros_per_call: Option<u128>,
    /// D5's Tier-2 price list; required (and parsed) when `meter_tier == 2`.
    pricing: Option<Pricing>,
}

/// What `dispatch` reports back besides its result: the budget plane it opened (see the module
/// doc) and the registered provider the connector record named, once it resolved.
#[derive(Default)]
struct DispatchOut {
    plane: Option<BudgetPlane>,
    provider: Option<&'static str>,
    /// The budget root and reservation seq, set the moment the reserve succeeds, so the audit
    /// line names them on every later exit, pre-send releases included.
    reserved: Option<(String, u128)>,
    /// The connector record's metering tier, set with `provider`.
    meter_tier: Option<u8>,
}

#[allow(clippy::too_many_arguments)]
fn dispatch(
    ctx: &ExecCtx,
    cfg: &EgressConfig,
    principal: &Principal,
    billed_principal: &Principal,
    account: &CostAccount,
    verb: &str,
    req: &CompletionRequest,
    deadline: Option<std::time::Instant>,
    scope: Option<&crate::write_scope::TreeWriteScope>,
    out: &mut DispatchOut,
) -> Result<MediatedResponse, LlmError> {
    // D2.1 (ADR-0094, reused): a credentialed call on behalf of nobody is
    // unattributable.
    if principal.is_anonymous() {
        return Err(EgressError::new(
            egress::EGRESS_DENIED,
            "a typed connector call requires an authenticated principal; rule anonymous".to_string(),
        ));
    }
    // D2.1 / the ADR-0093 D3 precedent: a path-scoped sub-token's v1
    // authority is one read operation, and nothing this surface does is that.
    if principal.sub_scope.is_some() {
        return Err(EgressError::new(
            egress::EGRESS_DENIED,
            "a path-scoped sub-token may not spend a mediated credential; rule \
             sub-token"
                .to_string(),
        ));
    }
    if !egress::valid_object_path(&req.connector) {
        return Err(EgressError::new(
            egress::EGRESS_CONNECTOR_INVALID,
            format!("connector path {:?} is not an object path; rule connector-path", req.connector),
        ));
    }
    // D3: the use-grant is `read` on the connector, evaluated under THIS
    // principal through the host's ordinary object read path (D1 rule 3).
    let unread = || {
        EgressError::new(
            egress::EGRESS_DENIED,
            format!("no connector readable at {:?} for this principal; rule connector-read", req.connector),
        )
    };
    let (record, withheld) = ctx
        .read_object_for_use(&req.connector, principal)
        .map_err(|_| {
            EgressError::new(
                "unavailable",
                "the connector's record could not be read from the object store".to_string(),
            )
        })?
        .ok_or_else(unread)?;
    // D1 rules 1 + 3 (reused verbatim by D2).
    let own_policy = ctx.object_own_policy_raw(&req.connector).map_err(|_| egress::connector_unreadable())?;
    let policy = egress::connector_policy(own_policy, &req.connector)?;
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
    // A store fault reading the owner refuses the call (fail closed) as `unavailable`; it is not an unowned connector.
    let owner_unreadable = || {
        EgressError::new("unavailable", "the connector's record could not be read from the object store".to_string())
    };
    // ADR-0187: a scoped call goes only through a connector the scoping caller owns, decided here, after the read checks
    // (a non-reader learns no owner) and before any quota, slot, budget or send. An unscoped call reads the owner at the
    // budget step, as before.
    let early_owner = match scope {
        Some(s) => {
            let owner = ctx.object_owner(&req.connector).map_err(|_| owner_unreadable())?;
            if !owner.as_deref().is_some_and(|o| s.admits_owner(o)) {
                return Err(EgressError::new("forbidden", crate::write_scope::CONNECTOR_REFUSAL.to_string()));
            }
            Some(owner)
        }
        None => None,
    };
    egress::refuse_withheld(&req.connector, &withheld, HOST_READ_MEMBERS)?;
    let parsed = validate_llm_record(&req.connector, &record)?;
    // The metering label: set only once the record names a registered provider.
    out.provider = Some(parsed.provider);
    out.meter_tier = Some(parsed.meter_tier);
    // D3 caps, each refused BEFORE the send.
    if req.messages.len() > MAX_MESSAGES {
        return Err(EgressError::new(
            LLM_REQUEST_TOO_LARGE,
            format!("{} messages exceeds the {MAX_MESSAGES}-message cap; rule max-messages", req.messages.len()),
        ));
    }
    let model = resolve_model(&req.connector, &parsed, req.model.as_deref())?;
    // M-9(b): a STATED choice, not an incidental `unwrap_or` — D3 says
    // "absent ⇒ the connector's or host's default", and this module reads no
    // per-connector default (the module doc's seam note), so an absent
    // request value defaults to the CEILING itself. Deliberate: every call
    // is still D3-bounded either way, and a connector wanting a lower
    // default must say so per-request until a connector-level default lands.
    let max_output_tokens = req.max_output_tokens.unwrap_or(MAX_OUTPUT_TOKENS).min(MAX_OUTPUT_TOKENS);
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
    let mut prepared = Prepared {
        connector: req.connector.clone(),
        destination: parsed.destination.clone(),
        // The module doc's seam note: host ceilings only, no per-connector
        // `limits` override yet.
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
    if let Some(hit) = ctx.quotas().egress_exceeded_account(account) {
        return Err(EgressError::new(egress::QUOTA, format!("{}; rule quota", hit.detail())));
    }
    // D6: the process-wide in-flight bound, held for the whole round-trip.
    let _slot = cfg.try_acquire_slot().ok_or_else(|| {
        EgressError::new(
            "unavailable",
            format!(
                "all {} mediated-egress slots are in flight (RESTACT_EGRESS_MAX_INFLIGHT); rule \
                 in-flight",
                cfg.ceilings.max_inflight
            ),
        )
    })?;
    // ADR-0095 D6: resolve the budget root (D2's
    // owner-equality) and reserve, right before the D4
    // credential splice — quota/in-flight above are routine, expected
    // refusals that must never open a reservation; everything below this
    // point (secret resolution, splice, send) is confined to what's left once
    // a reservation IS open, so a budget-exhausted call never reaches the
    // credential.
    let stored_owner = match early_owner {
        Some(owner) => owner,
        None => ctx.object_owner(&req.connector).map_err(|_| owner_unreadable())?,
    };
    let connector_owner = stored_owner.filter(|o| o != crate::store::UNMATCHABLE_OWNER).ok_or_else(|| {
        EgressError::new(
            budget::BUDGET_UNCONFIGURED,
            format!("connector {:?} carries no `$owner`; rule budget-unconfigured", req.connector),
        )
    })?;
    let budget_ref = budget::resolve_budget(ctx, parsed.budget.as_deref(), &connector_owner).map_err(budget_err)?;
    let wall_budget = Duration::from_millis(cfg.ceilings.max_wall_ms);
    let fold_after_ms = u128::from(cfg.ceilings.max_wall_ms) * FOLD_HORIZON_WALL_MULTIPLIER;
    // Zero at tier 0 (D5's table: "never records a usd figure"); the
    // connector's own conservative per-call reservation at tier ≥ 1
    // (required and parsed by `validate_llm_record`).
    let estimate_usd_micros = if parsed.meter_tier == 0 { 0 } else { parsed.estimate_usd_micros_per_call.unwrap_or(0) };
    let reservation = budget::reserve(
        ctx,
        &budget_ref,
        budget::ReserveRequest {
            // The billed principal is the real caller, not `principal` above (the switched frame under
            // `runs_as=owner`), keyed as the budget's owner would read it (ADR-0174).
            principal: budget_key(ctx, &budget_ref.owner, billed_principal)?,
            connector: req.connector.clone(),
            verb: verb.to_string(),
            meter_tier: parsed.meter_tier,
            estimate_usd_micros,
        },
        wall_budget,
        budget::system_now_ms(),
        fold_after_ms,
    )
    .map_err(budget_err)?;
    out.reserved = Some((
        budget_ref.state_path.strip_suffix("/state").unwrap_or(&budget_ref.state_path).to_string(),
        reservation.seq,
    ));
    // I5: `plane_out` is NOT set yet — everything from
    // here through the request build can still fail BEFORE the first byte of
    // the request leaves the socket, and a pre-send failure RELEASES the
    // reservation (never bills it, and never leaves it for the fold to
    // rediscover minutes later). `plane_out` is set only once we are about to
    // call `egress::send` — see below.
    //
    // D4: resolve the ONE declared secret reference — the SAME resolution
    // logic (two-sided binding, mount residency, read gate, resolve, the
    // D7.1 min-length/UTF-8 gates, scrub-learn) the untyped connector's
    // template splice uses — THEN build and send, all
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
        let read = |path: &str, princ: &Principal| Ok(ctx.read_object_for_use(path, princ)?.map(|(record, _)| record));
        let values = match egress::resolve_secret_refs(
            &ctx.secret_source(&read),
            &req.connector,
            std::slice::from_ref(&parsed.secret_ref),
            principal,
            &mut scrubber,
        ) {
            Ok(v) => v,
            Err(e) => {
                // I5: a pre-send failure RELEASES the
                // reservation rather than leaving it open for the fold to
                // rediscover minutes later. Best-effort: a release CAS
                // failure must never mask the real (secret-resolution)
                // error the caller needs to see.
                let _ = budget::release(
                    ctx,
                    &budget_ref,
                    &reservation,
                    wall_budget,
                    budget::system_now_ms(),
                    fold_after_ms,
                );
                return Err(e);
            }
        };
        // Exactly one entry, resolved (validated above and by
        // `resolve_secret_refs` itself, which is all-or-nothing) — a
        // missing/non-UTF-8 value here would mean `resolve_secret_refs`'s
        // own invariant broke; refused rather than `expect`ed (the host's
        // own zero-panic-on-request-paths rule).
        let credential_str = match values.get(parsed.secret_ref.as_str()).and_then(|v| v.expose_str()) {
            Some(s) => s,
            None => {
                let _ = budget::release(
                    ctx,
                    &budget_ref,
                    &reservation,
                    wall_budget,
                    budget::system_now_ms(),
                    fold_after_ms,
                );
                return Err(EgressError::new(
                    egress::SECRET_UNRESOLVABLE,
                    "the resolved credential was not present or not UTF-8 after \
                     resolve_secret_refs returned Ok — this indicates a bug in that function's \
                     own all-or-nothing invariant, not a caller error; rule \
                     secret-unresolvable"
                        .to_string(),
                ));
            }
        };
        let spliced = SplicedRequest {
            method: "POST".to_string(),
            path_and_query: format!("{}{ANTHROPIC_PATH}", parsed.path_prefix),
            headers: vec![
                (ANTHROPIC_CREDENTIAL_HEADER.to_string(), zeroize::Zeroizing::new(credential_str.to_string())),
                ("content-type".to_string(), zeroize::Zeroizing::new("application/json".to_string())),
                (ANTHROPIC_VERSION_HEADER.to_string(), zeroize::Zeroizing::new(ANTHROPIC_VERSION.to_string())),
            ],
            body: zeroize::Zeroizing::new(body),
        };
        if let Err(e) = egress::still_wanted(deadline) {
            let _ =
                budget::release(ctx, &budget_ref, &reservation, wall_budget, budget::system_now_ms(), fold_after_ms);
            return Err(e);
        }
        // I5: `plane_out` is set HERE, immediately before the send —
        // everything above this line (reserve, secret resolution, request
        // build) that could still fail released the reservation itself
        // rather than leaving it for `complete`'s post-parse reconcile;
        // everything from here on (the send itself, and any post-send
        // failure — timeout, upstream error, scrub failure) reconciles at
        // the estimate, conservative, never zero.
        out.plane = Some(BudgetPlane {
            budget: budget_ref,
            reservation,
            wall_budget,
            fold_after_ms,
            meter_tier: parsed.meter_tier,
            estimate_usd_micros,
            pricing: parsed.pricing.clone(),
        });
        // Cut to the frame's time left as late as this layer can: the connector, budget and secret steps
        // are behind us. `send` resolves the destination before ureq's clock starts, so a slow lookup is
        // not covered.
        if let Some(deadline) = deadline {
            let left = u64::try_from(deadline.saturating_duration_since(std::time::Instant::now()).as_millis())
                .unwrap_or(u64::MAX);
            prepared.limits.timeout_ms = prepared.limits.timeout_ms.min(left.max(1));
        }
        egress::send(cfg, &prepared, &spliced)
    })();
    // D7.1's backstop, applied to EVERY plane the caller can see — mirrors
    // `dispatch`'s own tail in `egress.rs` exactly: the resolve above and the
    // plane_out set both run INSIDE the same closure the send does, so a
    // refusal from ANY of them carries a `scrubber` that has already learned
    // every value resolved before whatever error ended it (the same C1,
    // fix-round-2 shape `egress.rs` uses; I-1), and a pre-send
    // failure releases the reservation before this closure ever returns
    // (I5).
    if scrubber.is_empty() {
        outcome
    } else {
        match outcome {
            Ok(mut r) => {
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
    }
}

/// The key a budget files `billed` under: what a verb owned by the budget's owner `owner` reads from
/// `identity.subject()` for that caller. Anonymous keeps its label, which names nobody. A host with
/// neither a key nor disclosure fails closed rather than keying by the real subject.
fn budget_key(ctx: &ExecCtx, owner: &str, billed: &Principal) -> Result<String, LlmError> {
    let Some(real) = &billed.subject else { return Ok(billed.label().to_string()) };
    ctx.identity()
        .visible_subject(owner, real)
        .ok_or_else(|| EgressError::new("internal", "the host holds no identity key".to_string()))
}

/// D9's Tier-0 metering (ADR-0094 D6's dimensions, reused): debits the SAME
/// per-tenant quota ledger a mediated HTTP call does — `ExecCtx::quotas()` is
/// the identical `Arc<Quotas>` `AppState::exec`'s own `quota_debit_egress`
/// trait method delegates to.
fn meter(ctx: &ExecCtx, account: &CostAccount, outcome: &Result<MediatedResponse, LlmError>) {
    let m = match outcome {
        Ok(r) => r.metering.clone(),
        Err(e) => e.metering.clone(),
    };
    ctx.quotas().debit_egress_account(account, m.bytes_in.saturating_add(m.bytes_out), m.wall_ms);
}

/// How the provider call ended, for the audit line: `ok` or the refusal's code, and the provider's status.
fn audit_result(outcome: &Result<MediatedResponse, LlmError>) -> (&'static str, Option<u16>) {
    match outcome {
        Ok(r) => ("ok", Some(r.status)),
        Err(e) => (e.code, None),
    }
}

/// The metering half of the audit line; each part is `None`, printed `-`, when the call never learned it.
#[derive(Default)]
struct AuditMeter {
    /// The connector's metering tier, known once its record validated as an `llm` connector.
    tier: Option<u8>,
    /// Input, output and cache-read tokens as the provider reported them.
    tokens: Option<(u64, u64, u64)>,
    /// The cost sent to the ledger in USD micros, and whether it is an estimate.
    cost: Option<(u128, bool)>,
}

/// D9's audit record, on the host's standard logging surface (stderr) — never
/// the prompt, never the completion. A distinct line prefix (`llm-audit:`)
/// from the untyped connector's `egress-audit:` (both greppable
/// independently); `escape_field` guards the same forging concern.
fn audit(
    connector: &str,
    principal: &Principal,
    billed: &Principal,
    requested_model: Option<&str>,
    reservation: Option<(&str, u128)>,
    sent: (&'static str, Option<u16>),
    metered: &AuditMeter,
) {
    tracing::info!(
        target: crate::telemetry::facade::TARGET_GUEST_AUDIT_LLM,
        "{}",
        audit_line(connector, principal, billed, requested_model, reservation, sent, metered)
    );
}

/// [`audit`]'s formatted line, split out (M-3, fix round 1) so a test can
/// assert directly on the string a `#[cfg(test)]` can't otherwise observe
/// (`audit` today hands this to a `tracing::info!` event, which — at the
/// admitting `RESTACT_LOG` filter — writes to stderr and nowhere else;
/// m-3, review B6-c34.md corrects the prior unconditional "only ever writes
/// to stderr" claim, which predates ADR-0100 B.6 cluster 4's conversion and
/// does not account for an explicit filter that disables `restact.guest.*`)
/// — the credential must never appear here, and now that claim is checked,
/// not only read.
fn audit_line(
    connector: &str,
    principal: &Principal,
    billed: &Principal,
    requested_model: Option<&str>,
    reservation: Option<(&str, u128)>,
    sent: (&'static str, Option<u16>),
    metered: &AuditMeter,
) -> String {
    fn or_dash(v: Option<impl std::fmt::Display>) -> String {
        v.map_or_else(|| "-".to_string(), |v| v.to_string())
    }
    let (result, status) = (sent.0, or_dash(sent.1));
    // Each field a caller, a guest or a record owner chooses goes through `escape_field`, which
    // escapes space, tab and backslash as well as controls, so none can open a forged token
    // ahead of a later field.
    format!(
        "llm-audit: connector={} principal={} invoker={} provider={ANTHROPIC_MESSAGES_V1} model={} \
         budget={} seq={} outcome={result} status={status} kind={} meter_tier={} input_tokens={} \
         output_tokens={} cache_read_tokens={} usd_micros={} estimate={} ts={}",
        egress::escape_field(connector),
        egress::escape_field(principal.label()),
        egress::escape_field(billed.label()),
        requested_model.map(egress::escape_field).unwrap_or(std::borrow::Cow::Borrowed("-")),
        reservation.map(|(b, _)| egress::escape_field(b)).unwrap_or(std::borrow::Cow::Borrowed("-")),
        or_dash(reservation.map(|(_, n)| n)),
        or_dash(metered.tier.map(|_| "llm")),
        or_dash(metered.tier),
        or_dash(metered.tokens.map(|t| t.0)),
        or_dash(metered.tokens.map(|t| t.1)),
        or_dash(metered.tokens.map(|t| t.2)),
        or_dash(metered.cost.map(|c| c.0)),
        or_dash(metered.cost.map(|c| c.1)),
        crate::store::now_unix(),
    )
}

/// M-9(a) fix round 1: the shape rule for a typed `llm`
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

/// The connector members [`validate_llm_record`] reads; `limits` is not one.
const HOST_READ_MEMBERS: &[&str] = &[
    "kind",
    "destination",
    "provider",
    "budget",
    "splice",
    "secretRefs",
    "models",
    "pathPrefixes",
    "meterTier",
    "estimateUsdMicrosPerCall",
    "pricing",
];

/// D2: validate a connector record for the `llm` interface — `kind` must be
/// `"llm"`, `provider` must be a registered/implemented row, `destination`
/// is ADR-0094 D1's member reused verbatim, exactly one `secretRefs` entry
/// with NO `splice` present (a typed connector MUST NOT carry one), and an
/// optional `models`/`pathPrefixes`. Every host-read member fails closed on a
/// non-string stored value (never read as absent).
fn validate_llm_record(connector: &str, record: &crate::store::Attrs) -> Result<LlmConnectorRecord, LlmError> {
    let invalid = |rule: &str, why: String| {
        EgressError::new(egress::EGRESS_CONNECTOR_INVALID, format!("connector {connector:?}: {why}; rule {rule}"))
    };
    let member = |key: &str, rule: &str| str_member(&invalid, record, key, rule);
    match member("kind", "connector-kind")? {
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
    let provider = member("provider", "provider")?.ok_or_else(|| invalid("provider", "no `provider` member".into()))?;
    // Fix round 1 (I-3): D2's table and the LLM Providers registry's
    // own Notes (added by THIS commit) draw a two-arm distinction —
    // unregistered/unversioned ⇒ `egress-connector-invalid`,
    // registered-but-retired ⇒ `llm-provider-unsupported`. Today's registry
    // has exactly one row, so every non-`anthropic-messages/v1` value is
    // UNREGISTERED, not merely unimplemented, and the wrong code was being
    // returned for it.
    let Some(registered) = REGISTERED_PROVIDERS.iter().copied().find(|p| *p == provider) else {
        return Err(EgressError::new(
            egress::EGRESS_CONNECTOR_INVALID,
            format!(
                "connector {connector:?} declares provider {provider:?}, which is not a \
                 registered row in the REST:ACT LLM Providers registry; rule egress-connector-invalid"
            ),
        ));
    };
    if provider != ANTHROPIC_MESSAGES_V1 {
        // Reachable once a second row registers and this host has not yet
        // shipped its adapter — a host MAY retire/not-yet-implement an
        // adapter for a value the REGISTRY still recognizes (D3).
        return Err(EgressError::new(
            LLM_PROVIDER_UNSUPPORTED,
            format!(
                "connector {connector:?} declares provider {provider:?}, which this host does \
                 not implement (only {ANTHROPIC_MESSAGES_V1:?}; see the REST:ACT LLM Providers registry); \
                 rule llm-provider-unsupported"
            ),
        ));
    }
    // Fix round 1 (I-4): D2 — "`budget` | yes for `llm` | ... A connector
    // with no `budget` cannot be used for `llm` (`budget-unconfigured`)."
    // This is an ADMISSION check ONLY — presence, nothing more. This code
    // never reads the named root, never reserves, never reconciles; that
    // whole plane (the `<budget>/state` CAS'd aggregate, reserve/reconcile,
    // `budget-exhausted`) is the budget plane's. This refusal is the fail-closed
    // placeholder the real `resolve_budget` replaces — it MUST land
    // before a guest can import `llm` or the
    // `llm-connector` discovery token makes this interface reachable, so
    // that neither task hands out a spend-capable interface with an
    // unenforced admission gate.
    if !record.contains_key("budget") {
        return Err(EgressError::new(
            BUDGET_UNCONFIGURED,
            format!(
                "connector {connector:?} declares no `budget` member; an `llm` connector \
                 cannot be used with no budget root configured; rule \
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
             by the provider registry row, never an owner-written template"
                .into(),
        ));
    }
    let secret_refs = parse_secret_refs(&invalid, record)?;
    if secret_refs.len() != 1 {
        return Err(invalid(
            "secret-refs",
            format!("an `llm` connector must declare exactly ONE `secretRefs` entry; found {}", secret_refs.len()),
        ));
    }
    let (models_default, models_allowed) = match member("models", "models")? {
        None => (None, None),
        Some(raw) => {
            let bad = |why: &str| invalid("models", why.into());
            let v: Value = serde_json::from_str(raw).map_err(|_| bad("`models` is not JSON"))?;
            let obj = v.as_object().ok_or_else(|| bad("`models` is not a JSON object"))?;
            let default = match obj.get("default") {
                None => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => return Err(bad("`models.default` is not a string")),
            };
            let allowed = match obj.get("allowed") {
                None => None,
                Some(Value::Array(arr)) => Some(
                    arr.iter()
                        .map(|x| x.as_str().map(str::to_string))
                        .collect::<Option<Vec<_>>>()
                        .ok_or_else(|| bad("a `models.allowed` entry is not a string"))?,
                ),
                Some(_) => return Err(bad("`models.allowed` is not a JSON array")),
            };
            (default, allowed)
        }
    };
    // `pathPrefixes` (D2, reused): honored here only as a single optional
    // base-path PREFIX ahead of the provider's fixed path — see the module
    // doc's seam note for why the full CONTAINMENT machinery (`request_path_ok`
    // + `url_path_under`, a target path checked against a prefix LIST) does
    // not apply here: there is no caller-chosen target to check against a
    // list, only this one owner-authored value that gets spliced directly
    // ahead of the fixed `/v1/messages`. M-9(a) fix round 1:
    // the SHAPE of that one value is still validated, deliberately with a
    // NARROWER, LOCAL check (`llm_path_prefix_ok`, immediately below) rather
    // than reusing `egress::request_path_ok` wholesale — that function's
    // segment-`.`/`..`/percent-encoding rules exist for its own two-sided
    // containment job and were never audited against splicing (a `?`/`#`
    // inside a segment passes it clean, since neither is illegal in a bare
    // path segment); changing `request_path_ok` itself to close that would
    // touch every existing untyped-connector call site for a risk that is
    // specific to concatenation, not containment.
    let path_prefix = match member("pathPrefixes", "path-prefixes")? {
        None => String::new(),
        Some(raw) => {
            let v: Value =
                serde_json::from_str(raw).map_err(|_| invalid("path-prefixes", "`pathPrefixes` is not JSON".into()))?;
            let bad = |why: &str| invalid("path-prefixes", why.into());
            let arr = v.as_array().ok_or_else(|| bad("`pathPrefixes` is not a JSON array"))?;
            let first = arr.first().ok_or_else(|| bad("`pathPrefixes` is an empty array"))?;
            if arr.iter().any(|x| !x.is_string()) {
                return Err(bad("a `pathPrefixes` entry is not a string"));
            }
            first.as_str().unwrap_or_default().trim_end_matches('/').to_string()
        }
    };
    if !path_prefix.is_empty() {
        if let Err(reason) = llm_path_prefix_ok(&path_prefix) {
            return Err(invalid(
                "path-prefix-invalid",
                format!("`pathPrefixes[0]` {path_prefix:?} is not a usable base path: {reason}"),
            ));
        }
    }
    let secret_ref = secret_refs.into_iter().next().ok_or_else(|| {
        invalid("secret-refs", "internal: secretRefs length was checked == 1 but is now empty".into())
    })?;

    // ADR-0095 D6: `budget`/`meterTier`/`pricing`/
    // `estimateUsdMicrosPerCall`, read by name only: this validator rejects a
    // MALFORMED member and never resolves anything against the store. `resolve_budget`
    // (`budget.rs`) checks the root's state, owner and policy but not its path's shape,
    // so that is checked here. It trims a trailing `/`, so one is accepted.
    let budget = member("budget", "budget")?.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if budget.as_deref().is_some_and(|root| !egress::valid_object_path(root.trim_end_matches('/'))) {
        return Err(invalid("budget", "`budget` is not a valid object path".into()));
    }
    let meter_tier: u8 = match member("meterTier", "meter-tier")? {
        None | Some("0") => 0,
        Some("1") => 1,
        Some("2") => 2,
        Some(other) => {
            return Err(invalid("meter-tier", format!("`meterTier` must be \"0\", \"1\", or \"2\"; found {other:?}")))
        }
    };
    let estimate_usd_micros_per_call = match member("estimateUsdMicrosPerCall", "estimate-usd-micros-per-call")? {
        None if meter_tier == 0 => None,
        None => {
            return Err(invalid(
                "estimate-usd-micros-per-call",
                format!("`estimateUsdMicrosPerCall` is required when `meterTier` is {meter_tier}"),
            ))
        }
        Some(raw) => Some(crate::budget::parse_dec(raw).ok_or_else(|| {
            invalid(
                "estimate-usd-micros-per-call",
                format!("`estimateUsdMicrosPerCall` {raw:?} is not a usable decimal-integer string"),
            )
        })?),
    };
    let pricing = match member("pricing", "pricing")? {
        None if meter_tier < 2 => None,
        None => return Err(invalid("pricing", "`pricing` is required when `meterTier` is \"2\"".into())),
        Some(raw) => {
            let v: Value = serde_json::from_str(raw).map_err(|_| invalid("pricing", "`pricing` is not JSON".into()))?;
            let member = |name: &'static str| -> Result<u128, LlmError> {
                v.get(name).and_then(Value::as_str).and_then(crate::budget::parse_dec).ok_or_else(|| {
                    invalid("pricing", format!("`pricing.{name}` is missing or not a usable decimal-integer string"))
                })
            };
            Some(Pricing {
                input_per_mtok: member("inputPerMTok")?,
                output_per_mtok: member("outputPerMTok")?,
                cache_read_per_mtok: member("cacheReadPerMTok")?,
            })
        }
    };

    Ok(LlmConnectorRecord {
        provider: registered,
        destination,
        secret_ref,
        models_default,
        models_allowed,
        path_prefix,
        budget,
        meter_tier,
        estimate_usd_micros_per_call,
        pricing,
    })
}

/// A host-read record member as a string: absent is `None`, a non-string is refused.
fn str_member<'a>(
    invalid: &impl Fn(&str, String) -> LlmError,
    record: &'a crate::store::Attrs,
    key: &str,
    rule: &str,
) -> Result<Option<&'a str>, LlmError> {
    match record.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(invalid(rule, format!("`{key}` is not a string"))),
    }
}

fn parse_secret_refs(
    invalid: &impl Fn(&str, String) -> LlmError,
    record: &crate::store::Attrs,
) -> Result<Vec<String>, LlmError> {
    match str_member(invalid, record, "secretRefs", "secret-refs")? {
        None => Ok(Vec::new()),
        Some(raw) => {
            let v: Value =
                serde_json::from_str(raw).map_err(|_| invalid("secret-refs", "`secretRefs` is not JSON".into()))?;
            let arr = v.as_array().ok_or_else(|| invalid("secret-refs", "`secretRefs` is not a JSON array".into()))?;
            let mut out = Vec::new();
            for item in arr {
                let p = item
                    .as_str()
                    .ok_or_else(|| invalid("secret-refs", "a `secretRefs` entry is not a string".into()))?;
                if !egress::valid_object_path(p) {
                    return Err(invalid("secret-refs", format!("`secretRefs` entry {p:?} is not an object path")));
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
fn resolve_model(connector: &str, parsed: &LlmConnectorRecord, requested: Option<&str>) -> Result<String, LlmError> {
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

/// Build the `anthropic-messages/v1` request body (the LLM Providers registry):
/// `{model, system?, messages[{role, content}], max_tokens, temperature?}`.
fn build_anthropic_request(model: &str, req: &CompletionRequest, max_output_tokens: u32) -> Result<Vec<u8>, LlmError> {
    if let Some(t) = req.temperature {
        if !t.is_finite() {
            return Err(EgressError::new("invalid-input", "temperature must be a finite number".to_string()));
        }
    }
    for (i, m) in req.messages.iter().enumerate() {
        if m.role != "user" && m.role != "assistant" {
            return Err(EgressError::new(
                "invalid-input",
                format!("`messages[{i}].role` must be \"user\" or \"assistant\""),
            ));
        }
    }
    let messages: Vec<Value> = req.messages.iter().map(|m| json!({"role": m.role, "content": m.content})).collect();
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
    serde_json::to_vec(&body)
        .map_err(|e| EgressError::new("invalid-input", format!("could not serialize the request: {e}")))
}

/// Parse the `anthropic-messages/v1` response (the LLM Providers registry):
/// `{content[{type:"text", text}], model, stop_reason, usage}`. Text content
/// blocks only; a block left out of `text` sets `dropped_content` (the
/// registry row). A non-2xx status, a truncated body (D6), or a
/// non-JSON body all refuse `llm-upstream-error` with a BOUNDED, SCRUBBED
/// excerpt — never the raw body.
fn parse_anthropic_response(
    resp: MediatedResponse,
    model_requested: Option<&str>,
) -> Result<CompletionResponse, LlmError> {
    const EXCERPT_LEN: usize = 512;
    let excerpt = || String::from_utf8_lossy(&resp.body[..resp.body.len().min(EXCERPT_LEN)]).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(EgressError::new(
            LLM_UPSTREAM_ERROR,
            format!("the provider responded {} to a completion request: {}", resp.status, excerpt()),
        )
        .with_metering(resp.metering));
    }
    if resp.truncated {
        return Err(EgressError::new(
            LLM_UPSTREAM_ERROR,
            "the provider's response was truncated at the response size ceiling before it \
             could be parsed"
                .to_string(),
        )
        .with_metering(resp.metering));
    }
    let v: Value = serde_json::from_slice(&resp.body).map_err(|_| {
        EgressError::new(LLM_UPSTREAM_ERROR, format!("the provider's response was not valid JSON: {}", excerpt()))
            .with_metering(resp.metering.clone())
    })?;
    // A text block whose `text` is not a string is left out too, so it counts as dropped.
    let is_text = |b: &Value| {
        b.get("type").and_then(Value::as_str) == Some("text") && b.get("text").is_some_and(Value::is_string)
    };
    // A `content` that is present but not a list was not kept either.
    let dropped_content =
        v.get("content").is_some_and(|c| !c.as_array().is_some_and(|blocks| blocks.iter().all(is_text)));
    let text = v
        .get("content")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|b| is_text(b))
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
    let get_u64 = |member: &str| usage_v.and_then(|u| u.get(member)).and_then(Value::as_u64).unwrap_or(0);
    Ok(CompletionResponse {
        text,
        dropped_content,
        stop_reason,
        model,
        usage: Usage {
            input_tokens: get_u64("input_tokens"),
            output_tokens: get_u64("output_tokens"),
            cache_read_tokens: get_u64("cache_read_input_tokens"),
            // `complete` overwrites both of these once
            // `budget::reconcile` has run — this parse never knows the
            // connector's tier or pricing.
            estimated_usd_micros: None,
            meter_tier: 0,
            has_usage_block: usage_v.is_some(),
        },
    })
}

#[cfg(test)]
mod tests {
    use crate::store::AttrsExt;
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
    /// ADR-0095 D6: every `llm` connector requires a
    /// `budget` (D2), so every test fixture seeds one — `executor_with` seeds
    /// this root, owned by the SAME principal (`alice`) as `CONN` (B1's
    /// owner-equality), and `llm_connector`'s default attrs point at it.
    const BUDGET: &str = "ws/1/budget";
    /// The `verb` (D6's "concrete route") every test's `complete` call names —
    /// only its identity matters (it lands verbatim on the ledger row).
    const TEST_VERB: &str = "ws/1:doThing";

    fn alice() -> Principal {
        Principal { subject: Some("alice".into()), ..Default::default() }
    }

    /// D6.5's "real caller": distinct from `alice` (the connector's owner,
    /// who always holds the use-grant on an owner-only connector) — used to
    /// prove billing lands on the BILLED principal, never the acting one.
    fn bob() -> Principal {
        Principal { subject: Some("bob".into()), ..Default::default() }
    }

    // ---- a tiny loopback stub (its own handler: egress.rs's `Listener` is test-private
    // there, and this one reads until `Content-Length` is satisfied)

    /// The bind, keep-bound, stop and wake-up core is `test_support::LoopbackServer`
    /// (restact#1033, restact#1054); its `addr` and `handle` read through `Deref`.
    struct Listener {
        server: crate::tests::test_support::LoopbackServer,
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl std::ops::Deref for Listener {
        type Target = crate::tests::test_support::LoopbackServer;
        fn deref(&self) -> &Self::Target {
            &self.server
        }
    }

    impl Listener {
        fn start(reply: Vec<u8>) -> Self {
            Self::start_n(reply, 1)
        }

        /// Serves `connections` requests in turn with the same reply, for a test that makes
        /// more than one call against one stub.
        fn start_n(reply: Vec<u8>, connections: usize) -> Self {
            Self::start_observed(reply, connections, None)
        }

        /// [`start_n`](Self::start_n) that runs `on_request` once the request has arrived and before
        /// the reply goes out, so a test can read the store while the call is in flight.
        fn start_observed(reply: Vec<u8>, connections: usize, on_request: Option<Box<dyn Fn() + Send>>) -> Self {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let seen_w = seen.clone();
            // Bound on IPv4 loopback, and this thread's egress resolver is pinned to exactly that
            // address (restact#888): two lookups of "localhost" can disagree on which of `::1` /
            // `127.0.0.1` comes first under concurrent load, and the call then dials the family
            // nothing listens on. Every test here calls `complete` on its own thread, after its
            // latest `Listener::start`.
            let server = crate::tests::test_support::LoopbackServer::start("127.0.0.1:0", move |incoming| {
                for _ in 0..connections {
                    let Some(mut sock) = incoming.next() else {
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
                                .find_map(|l| l.strip_prefix("Content-Length:").or(l.strip_prefix("content-length:")))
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
                        if let Some(f) = &on_request {
                            f();
                        }
                        let _ = sock.write_all(&reply);
                        let _ = sock.flush();
                    }
                }
            });
            crate::egress::set_resolver_override(vec![server.addr]);
            Self { server, seen }
        }

        fn port(&self) -> u16 {
            self.addr.port()
        }

        fn requests(&self) -> Vec<String> {
            self.seen.lock().unwrap_or_else(|e| e.into_inner()).clone()
        }
    }

    fn ok_reply(body: &str) -> Vec<u8> {
        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len())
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
        fn resolve(&self, key: &str, version: &str) -> std::io::Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
            if key == self.key && version == "1" {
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
    fn llm_connector(port: u16, extra: &[(&str, &str)]) -> crate::store::Attrs {
        let destination = format!(r#"{{"host":"localhost","port":"{port}","tls":"required"}}"#);
        let mut m = BTreeMap::new();
        m.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
        m.insert("$policy".to_string(), serde_json::Value::from(OWNER_ONLY.to_string()));
        m.insert("kind".to_string(), serde_json::Value::from("llm".to_string()));
        m.insert("provider".to_string(), serde_json::Value::from(ANTHROPIC_MESSAGES_V1.to_string()));
        m.insert("destination".to_string(), serde_json::Value::from(destination));
        m.insert("secretRefs".to_string(), serde_json::Value::from(format!(r#"["{SECRET}"]"#)));
        m.insert(
            "models".to_string(),
            serde_json::Value::from(
                r#"{"default":"claude-3-5-sonnet","allowed":["claude-3-5-sonnet","claude-3-opus"]}"#.to_string(),
            ),
        );
        // I-4: D2 requires SOME `budget` member present (an
        // object PATH). The real budget plane reads PAST presence —
        // reserve/reconcile/release resolve this path's state — so the
        // fixture now names a real budget root every test's state seeds,
        // not a fixed placeholder no code reads past.
        m.insert("budget".to_string(), serde_json::Value::from(BUDGET.to_string()));
        for (k, v) in extra {
            if v.is_empty() {
                m.remove(*k);
            } else {
                m.insert((*k).to_string(), serde_json::Value::from((*v).to_string()));
            }
        }
        m
    }

    fn secret_obj() -> crate::store::Attrs {
        let mut m = BTreeMap::new();
        m.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
        m.insert("$policy".to_string(), serde_json::Value::from(OWNER_ONLY.to_string()));
        m.insert("version".to_string(), serde_json::Value::from("1"));
        m.insert("connectors".to_string(), serde_json::Value::from(format!(r#"["{CONN}"]"#)));
        m
    }

    /// A validly-governed, freshly-seeded `<BUDGET>/state` — `alice`-owned
    /// (B1), owner-only `write`/`delete` (`budget-ungoverned` otherwise), no
    /// ceilings configured (so no test here hits `budget-exhausted` unless it
    /// seeds one itself — that matrix lives in `budget::tests` and this
    /// module's own D6 integration tests).
    fn budget_state() -> crate::store::Attrs {
        let mut m = BTreeMap::new();
        m.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
        m.insert("$policy".to_string(), serde_json::Value::from(OWNER_ONLY.to_string()));
        m.insert(
            "totals".to_string(),
            serde_json::Value::from(r#"{"periodStart":"0","nextLedgerSeq":"1"}"#.to_string()),
        );
        m
    }

    fn egress_config() -> EgressConfig {
        EgressConfig {
            allow: vec![AllowEntry { host: "localhost".into(), wildcard: false, port: None, loopback: true }],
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
        executor_with_budget(port, connector_extra, &[])
    }

    /// [`executor_with`], with `budget_extra` merged over the default
    /// `<BUDGET>/state` attrs (same remove-if-empty convention as
    /// `llm_connector`'s own `extra`) — the D6 ceiling/tier matrix's fixture.
    fn executor_with_budget(
        port: u16,
        connector_extra: &[(&str, &str)],
        budget_extra: &[(&str, &str)],
    ) -> Arc<WasmtimeExecutor> {
        executor_over(llm_connector(port, connector_extra), budget_extra)
    }

    /// [`executor_with_budget`] over an already-built connector record, so a
    /// test can store a member as a NON-string `Value`.
    fn executor_over(connector: crate::store::Attrs, budget_extra: &[(&str, &str)]) -> Arc<WasmtimeExecutor> {
        executor_on(Arc::new(MemStore::new()), connector, budget_extra)
    }

    /// [`executor_over`] on a caller-supplied store, seeded through it.
    fn executor_on(
        store: Arc<dyn crate::store::Store>,
        connector: crate::store::Attrs,
        budget_extra: &[(&str, &str)],
    ) -> Arc<WasmtimeExecutor> {
        seed(store.as_ref(), &connector, budget_extra);
        wire(WasmtimeExecutor::new(store).expect("build executor"))
    }

    /// The connector, its secret and the budget state, all owned by the connector's `$owner`.
    fn seed(store: &dyn crate::store::Store, connector: &crate::store::Attrs, budget_extra: &[(&str, &str)]) {
        store.put_attrs(CONN, connector).expect("seed connector");
        let mut secret = secret_obj();
        if let Some(owner) = connector.get("$owner") {
            secret.insert("$owner".to_string(), owner.clone());
        }
        store.put_attrs(SECRET, &secret).expect("seed secret");
        let mut budget = budget_state();
        for (k, v) in budget_extra {
            if v.is_empty() {
                budget.remove(*k);
            } else {
                budget.insert((*k).to_string(), serde_json::Value::from((*v).to_string()));
            }
        }
        store.put_attrs(&format!("{BUDGET}/state"), &budget).expect("seed budget state");
    }

    /// The identity key every executor over `store` runs with (the same one on each ask).
    fn identity_key(store: &dyn crate::store::Store) -> zeroize::Zeroizing<[u8; 32]> {
        crate::identity::IdentityConfig::for_store(store).expect("identity config").key.expect("a stored key")
    }

    /// What a verb owned by `owner` reads from `identity.subject()` for `subject` on a host that does not
    /// disclose: the value the budget must key that caller by when `owner` owns the budget.
    fn pw(key: &[u8; 32], owner: &str, subject: &str) -> String {
        crate::identity::pairwise(key, owner, subject)
    }

    /// [`pw`] under the key `exec` runs with.
    fn exec_pw(exec: &WasmtimeExecutor, owner: &str, subject: &str) -> String {
        pw(exec.identity().key.as_ref().expect("the executor holds a key"), owner, subject)
    }

    /// [`executor_on`] over a host whose identity config `adjust` has edited (a key from `for_store`).
    fn executor_with_identity(
        connector: crate::store::Attrs,
        budget_extra: &[(&str, &str)],
        adjust: impl FnOnce(&mut crate::identity::IdentityConfig),
    ) -> Arc<WasmtimeExecutor> {
        let store: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
        seed(store.as_ref(), &connector, budget_extra);
        let mut identity = crate::identity::IdentityConfig::for_store(store.as_ref()).expect("identity config");
        adjust(&mut identity);
        let coordinator: Arc<dyn crate::coordinator::Coordinator> =
            Arc::new(crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator"));
        let page_key = crate::page_token::server_key(store.as_ref()).expect("page-token key");
        let exec = WasmtimeExecutor::with_backends_and_cache(
            store,
            coordinator,
            Arc::new(crate::quota::Quotas::from_env()),
            crate::wasm_exec::StoreRole::Worker,
            None,
            page_key,
            identity,
            crate::wasi_limits::WasiLimits::default(),
            crate::wasm_exec::component_charge::default_bound(),
        )
        .expect("build executor");
        wire(exec)
    }

    /// A host that holds a key AND discloses real identities (`RESTACT_IDENTITY_DISCLOSE_REAL`).
    fn executor_disclosing(connector: crate::store::Attrs, budget_extra: &[(&str, &str)]) -> Arc<WasmtimeExecutor> {
        executor_with_identity(connector, budget_extra, |i| i.disclose_real = true)
    }

    fn wire(mut exec: WasmtimeExecutor) -> Arc<WasmtimeExecutor> {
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
        vec![Message { role: "user".to_string(), content: "hi".to_string() }]
    }

    #[test]
    fn a_served_listener_keeps_cases() {
        /// restact#1033: after the one-shot listener has served its last connection and its thread
        /// has finished, the port stays bound until `Drop`, so no other listener can be handed it
        /// (and `Drop`'s wake-up connect can never reach someone else's socket). The release on
        /// `Drop` is checked once, in `test_support`, on a port no parallel test can take (restact#1093).
        fn a_served_listener_keeps_its_port_bound_until_drop() {
            use std::io::{Read, Write};
            let l = Listener::start(ok_reply("{}"));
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
        /// A store fault while reading the connector's owner refuses the call as 503 `unavailable`,
        /// never an unowned-connector answer and never a retired code.
        fn a_store_fault_reading_the_connector_owner_is_503_unavailable() {
            use crate::tests::fault_store_tests::FaultStore;
            let listener = Listener::start(ok_reply(r#"{}"#));
            let store = FaultStore::new(Arc::new(MemStore::new()));
            let exec = executor_on(store.clone(), llm_connector(listener.port(), &[]), &[]);
            // The owner read is the third read of the connector's record.
            store.fail_get_attrs_nth(CONN, 3);
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message()))
                .expect_err("store fault refuses");
            assert!(store.injected() >= 1, "the fault fired");
            assert_eq!((err.code, err.status()), ("unavailable", 503u16), "{}", err.detail);
            assert!(err.detail.contains("could not be read"), "{}", err.detail);
            assert!(listener.requests().is_empty(), "nothing was sent");
        }
        /// A store fault on any early read of the connector record is `unavailable`, never the
        /// "no connector readable" denial that an absent record gets.
        fn a_store_fault_reading_the_connector_record_is_503_unavailable_not_denied() {
            use crate::tests::fault_store_tests::FaultStore;
            // Reads 1 to 3 are the record, its own policy and its owner.
            for n in 1..=3 {
                let listener = Listener::start(ok_reply(r#"{}"#));
                let store = FaultStore::new(Arc::new(MemStore::new()));
                let exec = executor_on(store.clone(), llm_connector(listener.port(), &[]), &[]);
                store.fail_get_attrs_nth(CONN, n);
                let err =
                    complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect_err("fault refuses");
                assert!(store.injected() >= 1, "read {n}: the fault never fired");
                assert_eq!((err.code, err.status()), ("unavailable", 503u16), "read {n}: {}", err.detail);
                assert!(listener.requests().is_empty(), "read {n}: nothing was sent");
            }
        }
        /// A store fault on the secret reference is `unavailable`, not the denial an absent one gets,
        /// and the reservation is released.
        fn a_store_fault_reading_a_secret_reference_is_503_unavailable_and_releases_the_reservation() {
            use crate::tests::fault_store_tests::FaultStore;
            let listener = Listener::start(ok_reply(r#"{}"#));
            let store = FaultStore::new(Arc::new(MemStore::new()));
            let connector = llm_connector(listener.port(), &[("meterTier", "1"), ("estimateUsdMicrosPerCall", "500")]);
            let exec = executor_on(store.clone(), connector, &[]);
            store.fail_get_attrs_nth(SECRET, 1);
            let err =
                complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect_err("fault refuses");
            assert!(store.injected() >= 1, "the fault fired");
            assert_eq!((err.code, err.status()), ("unavailable", 503u16), "{}", err.detail);
            assert!(!err.detail.contains("injected"), "no store error text: {}", err.detail);
            assert!(listener.requests().is_empty(), "nothing was sent");
            let totals = budget_totals(&exec);
            assert_eq!(totals.get("reservedUsdMicros").and_then(Value::as_str).unwrap_or("0"), "0");
            assert_eq!(totals.get("calls").and_then(Value::as_str).unwrap_or("0"), "0");
            assert_eq!(budget_row(&exec, 1).str_of("released"), Some("true"));
        }
        fn a_granted_action_completes_and_the_stub_saw_the_spliced_credential() {
            let listener = Listener::start(ok_reply(
                r#"{"content":[{"type":"text","text":"hello there"}],"model":"claude-3-5-sonnet",
                    "stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}}"#,
            ));
            let exec = executor_with(listener.port(), &[]);
            let resp = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect("completes");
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
                sent.to_ascii_lowercase().contains(&format!("x-api-key: {CREDENTIAL}").to_lowercase()),
                "the spliced credential header must reach the stub verbatim: {sent}"
            );
            assert!(sent.contains("anthropic-version: 2023-06-01"), "{sent}");
            // The credential never appears in the parsed response (it never could
            // — the response body came from the stub, which never echoes it).
            assert!(!resp.text.contains(CREDENTIAL));
        }
        crate::tests::test_support::run_cases!(
            a_served_listener_keeps_its_port_bound_until_drop,
            a_store_fault_reading_the_connector_owner_is_503_unavailable,
            a_store_fault_reading_the_connector_record_is_503_unavailable_not_denied,
            a_store_fault_reading_a_secret_reference_is_503_unavailable_and_releases_the_reservation,
            a_granted_action_completes_and_the_stub_saw_the_spliced_credential,
        );
    }

    #[test]
    fn the_credential_never_appears_cases() {
        /// D9: the credential never appears in the audit line either. Since
        /// `audit` writes to stderr (not capturable in-process here), this test
        /// instead proves the STRUCTURAL guarantee that makes that true: nothing
        /// in `dispatch`'s success path ever calls `escape_for_audit` (or
        /// anything else) on the resolved credential — only on `connector` and
        /// `requested_model`, both caller/owner-authored strings, never the
        /// secret. Cross-checked against `resolve_secret_refs`'s own scrub
        /// contract (D7.1): a value that never enters a formatted string in the
        /// first place needs no backstop.
        fn the_credential_never_appears_in_the_error_detail_on_a_provider_error() {
            let listener = Listener::start(status_reply(
                401,
                "Unauthorized",
                &format!(r#"{{"error":{{"message":"bad key {CREDENTIAL}"}}}}"#),
            ));
            let exec = executor_with(listener.port(), &[]);
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect_err("401 refuses");
            assert_eq!(err.code, LLM_UPSTREAM_ERROR);
            assert!(
                !err.detail.contains(CREDENTIAL),
                "the credential must never appear in an error detail, even one echoing the \
                 provider's own body: {}",
                err.detail
            );
        }
        /// `resolve_secret_refs` can itself refuse AFTER it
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
        fn a_post_learn_secret_refusal_is_scrubbed() {
            let secret_path = format!("ws/1/secrets/{CREDENTIAL}");
            let mut non_utf8 = CREDENTIAL.as_bytes().to_vec();
            non_utf8.push(0xFF);
            let listener = Listener::start(ok_reply(r#"{}"#));
            let store = Arc::new(MemStore::new());
            let mut connector = llm_connector(listener.port(), &[]);
            connector.insert("secretRefs".to_string(), serde_json::Value::from(format!(r#"["{secret_path}"]"#)));
            store.put_attrs(CONN, &connector).expect("seed connector");
            store.put_attrs(&secret_path, &secret_obj()).expect("seed secret");
            // This test builds its own store rather
            // than going through `executor_with`, so it must seed budget state
            // itself too, exactly like `executor_with_budget` does — the
            // resolve now reads PAST presence into the real `<budget>/state`.
            store.put_attrs(&format!("{BUDGET}/state"), &budget_state()).expect("seed budget state");
            let mut exec = WasmtimeExecutor::new(store).expect("build executor");
            exec.set_egress_config(Arc::new(egress_config()));
            exec.set_secrets_mount_pattern(Some(MOUNT.to_string()));
            exec.set_secrets_backend(Arc::new(FakeSecretsBackend { key: secret_path, value: non_utf8 }));
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message()))
                .expect_err("a non-UTF-8 resolved credential refuses");
            assert_eq!(err.code, egress::SECRET_NOT_UTF8, "{err}");
            assert!(
                !err.detail.contains(CREDENTIAL),
                "a refusal from resolve_secret_refs, which learns the value BEFORE this refusal \
                 fires, must be scrubbed exactly like a send() refusal: {}",
                err.detail
            );
            assert!(listener.requests().is_empty(), "a resolve-time refusal must never reach the network");
        }
        /// ADR-0100 B.6 cluster 4: `egress.rs`'s own `#[cfg(test)] mod tests`
        /// has a shape/field test for its `egress-audit:` line
        /// (`audit_line_for_prepared`'s test); this file had none for
        /// `llm-audit:` before this task (only the credential-leak-freedom test
        /// right below) — added per the cluster's brief ("process-level byte
        /// pins for `egress-audit` already exist ... add one for llm if none
        /// exists"). Pins the CONTENT (prefix + every field); the cluster's
        /// process-level pin file (`adr0100_b6_c34_mgmt_invoke_egress_llm.rs`)
        /// pins the enclosing `tracing::info!` call's level/target instead, per
        /// rule 9 — the two are deliberately non-overlapping.
        fn llm_audit_line_has_the_expected_prefix_and_fields() {
            let ok = Ok(MediatedResponse {
                status: 200,
                headers: vec![],
                body: b"{}".to_vec(),
                truncated: false,
                metering: Default::default(),
            });
            let line = audit_line(
                CONN,
                &alice(),
                &alice(),
                Some("claude-3-5-sonnet"),
                Some(("ws/1/budget", 7)),
                audit_result(&ok),
                &AuditMeter::default(),
            );
            assert!(line.starts_with("llm-audit: "), "{line}");
            assert!(line.contains(&format!("connector={CONN}")), "{line}");
            assert!(line.contains("principal=alice"), "{line}");
            assert!(line.contains("provider=anthropic-messages/v1"), "{line}");
            assert!(line.contains("model=claude-3-5-sonnet"), "{line}");
            assert!(line.contains(" budget=ws/1/budget seq=7 outcome=ok"), "{line}");
            assert!(line.contains("status=200"), "{line}");
            assert!(line.contains("ts="), "{line}");

            // A refusal is audited too, by CODE, and `requested_model: None`
            // renders as `-` (the same "nothing to name" spelling the egress
            // audit line uses for its own absent fields).
            let err = Err(EgressError::new(LLM_UPSTREAM_ERROR, "detail never logged".to_string()));
            let line = audit_line(CONN, &alice(), &alice(), None, None, audit_result(&err), &AuditMeter::default());
            assert!(line.contains("outcome=llm-upstream-error"), "{line}");
            assert!(line.contains("model=- budget=- seq=- outcome="), "{line}");
            assert!(!line.contains("detail never logged"), "{line}");
        }
        /// an IN-CRATE runtime pin through the REAL
        /// stderr path, chosen over a process-level test because `audit()` is
        /// reachable directly (it needs no network round trip, unlike a full
        /// mediated-llm call) — `EnvFilter::new(crate::telemetry::DEFAULT_LOG_FILTER)`
        /// (the DEFAULT `RESTACT_LOG`, i.e. unset) layered over the REAL
        /// `crate::telemetry::StderrFormat` (widened `private` -> `pub(crate)`
        /// this round, same-crate visibility only, so this file can build one
        /// directly instead of a hand-rolled stand-in that could drift from the
        /// real formatter), the exact `registry().with(filter).with(layer)` +
        /// `tracing::subscriber::with_default` pattern `telemetry.rs`'s own
        /// `default_filter_restact_dot_prefix_admits_custom_targets_rejects_non_dot_restact_prefix`
        /// uses. This pins THREE things `llm_audit_line_has_the_expected_prefix_and_fields`'s
        /// return-value `contains`-per-field checks (property 3's "insufficient"
        /// shape) cannot reach, in one assertion: (i) the DEFAULT filter admits
        /// `restact.guest.audit.llm` at INFO — `restact.=info`'s trailing-dot
        /// entry matches any `restact.`-prefixed custom target, including a
        /// `restact.guest.`-prefixed one (admission is orthogonal to
        /// `export_filter`'s SEPARATE guest exclusion, which governs OTLP export
        /// only, never stderr); (ii) the formatter's `"{}"` passthrough survives
        /// byte-for-byte (the assertion fails if a byte is
        /// inserted anywhere in the format string BEFORE ` ts=`, e.g. doubling
        /// one space, or if a byte is inserted inside the `ts=` digit run
        /// itself); (iii) the one `llm-audit: ` line `capture_audit_line` keeps is
        /// EXACTLY the expected bytes, with ONLY the `ts=` value's digits masked (the
        /// mask is `line.rsplit_once(" ts=")` plus an all-ASCII-digits assertion
        /// on the tail, not a bare `rfind("ts=")` that silently discards
        /// whatever follows the digits — a byte appended after the digit run,
        /// or a field appended after `ts=`, is NOT masked away and so is still
        /// caught by the equality check below).
        fn llm_audit_line_survives_the_default_filter_and_the_real_formatter_byte_for_byte() {
            let listener = Listener::start(ok_reply(OK_BODY));
            let exec = executor_with(listener.port(), &[]);
            let mut request = req(one_message());
            request.model = Some("claude-3-5-sonnet".to_string());
            let (result, line) = capture_audit_line(|| complete(exec.ctx(), &alice(), &alice(), TEST_VERB, request));
            result.expect("the call completes");
            // Mask ONLY the `ts=` value's digits; `rsplit_once`
            // keeps a byte appended after the digit run in `ts_tail`, so it is not masked away.
            let (head, ts_tail) =
                line.rsplit_once(" ts=").unwrap_or_else(|| panic!("expected \" ts=\" in the captured line: {line:?}"));
            assert!(
                !ts_tail.is_empty() && ts_tail.bytes().all(|b| b.is_ascii_digit()),
                "the ts= value must be one or more ASCII digits and nothing else (no trailing byte, \
                 no appended field); got tail {ts_tail:?} in line: {line:?}"
            );
            let masked = format!("{head} ts=<TS>");
            assert_eq!(
                masked,
                format!(
                    "llm-audit: connector={CONN} principal=alice invoker=alice provider=anthropic-messages/v1 \
                     model=claude-3-5-sonnet budget={BUDGET} seq=1 outcome=ok status=200 kind=llm meter_tier=0 \
                     input_tokens=1 output_tokens=1 cache_read_tokens=0 usd_micros=- estimate=- ts=<TS>"
                ),
                "the llm-audit: line must survive the default RESTACT_LOG filter and the real \
                 stderr formatter byte-for-byte (ts masked); got: {line:?}"
            );
        }
        crate::tests::test_support::run_cases!(
            the_credential_never_appears_in_the_error_detail_on_a_provider_error,
            a_post_learn_secret_refusal_is_scrubbed,
            llm_audit_line_has_the_expected_prefix_and_fields,
            llm_audit_line_survives_the_default_filter_and_the_real_formatter_byte_for_byte,
        );
    }

    #[test]
    fn the_credential_never_appears_in_the_audit_cases() {
        /// `audit_line` is a plain string-returning function, so this asserts directly that the credential never
        /// reaches the audit line, rather than only reading the source.
        fn the_credential_never_appears_in_the_audit_line() {
            let ok = Ok(MediatedResponse {
                status: 200,
                headers: vec![],
                body: format!(r#"{{"text":"irrelevant, contains {CREDENTIAL} on purpose"}}"#).into_bytes(),
                truncated: false,
                metering: Default::default(),
            });
            let line = audit_line(
                CONN,
                &alice(),
                &alice(),
                Some("claude-3-5-sonnet"),
                Some(("ws/1/budget", 7)),
                audit_result(&ok),
                &AuditMeter::default(),
            );
            assert!(
                !line.contains(CREDENTIAL),
                "the audit line must never carry the credential, even when the outcome's own body \
                 does: {line}"
            );

            let err = Err(EgressError::new(LLM_UPSTREAM_ERROR, format!("provider said: {CREDENTIAL}")));
            let line = audit_line(
                CONN,
                &alice(),
                &alice(),
                Some("claude-3-5-sonnet"),
                None,
                audit_result(&err),
                &AuditMeter::default(),
            );
            assert!(
                !line.contains(CREDENTIAL),
                "the audit line must never carry the credential from an error's own detail either: \
                 {line}"
            );
        }
        // ---- (1b) the RUNTIME posture on a token-less host -----------
        //
        // `deploy_source` never gates a JS-source verb's `llm` grant on egress
        // availability (ADR-0095 D4 — the shared runner's world is
        // a superset, not a per-verb fact, so there is no upload-time refusal for
        // that verb class; that's `wasm_exec::deploy`'s (component-only) job,
        // covered by `discovery.rs`'s `llm_connector_token_advertised_iff_the_feature_exists`
        // and `deploy.rs`'s own D8 tests). So a JS verb CAN be granted `llm` and
        // reach this call site on a host that never configured
        // `RESTACT_EGRESS_ALLOW` — this pins that the result is the core's
        // 501 `unsupported-feature` refusal,
        // reached via the SAME `ctx.egress_config()` read the D8 predicate itself
        // is defined over (`egress::llm_connector_available`) — never a
        // script-error 500, and never a hang.
        fn complete_refuses_unsupported_feature_on_a_token_less_host() {
            let store = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("build executor");
            // Deliberately no `set_egress_config` — the exact shape a JS verb
            // granted `llm` on a host with no `RESTACT_EGRESS_ALLOW` is in.
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message()))
                .expect_err("no egress configured must refuse, never dispatch");
            assert_eq!(
                err.code, "unsupported-feature",
                "must be the named unsupported-feature code, not a generic/script-error \
                 refusal: {err}"
            );
            assert_eq!(err.status(), 501, "the caller sees a stable, non-500 problem+json status: {err}");
        }
        /// A stored llm verb that runs after egress was switched off gets the core's answer for a
        /// feature the server does not have: 501 `unsupported-feature`. It carries no 404 and no llm-specific code.
        fn complete_without_egress_is_501_unsupported_feature() {
            let store = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("build executor");
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message()))
                .expect_err("no egress configured must refuse, never dispatch");
            assert_eq!(err.code, "unsupported-feature", "{err}");
            assert_eq!(err.status(), 501, "{err}");
        }
        /// The budget plane's own faults. A store fault is `unavailable` (503), anything else the plane
        /// was not expected to do is `internal` (500). Neither is the unregistered code that fell to 422.
        fn a_budget_plane_fault_is_internal_or_unavailable_never_a_422() {
            let internal = |e: InvokeError| budget_err(e);
            for e in [
                InvokeError::Refused { code: "some-unexpected-code".into(), detail: "x".into() },
                InvokeError::Internal("damaged".into()),
                InvokeError::Timeout,
            ] {
                let got = internal(e);
                assert_eq!((got.code, got.status()), ("internal", 500), "{got}");
            }
            let got = budget_err(InvokeError::Unavailable("store".into()));
            assert_eq!((got.code, got.status()), ("unavailable", 503), "a store fault: {got}");
        }
        crate::tests::test_support::run_cases!(
            the_credential_never_appears_in_the_audit_line,
            complete_refuses_unsupported_feature_on_a_token_less_host,
            complete_without_egress_is_501_unsupported_feature,
            a_budget_plane_fault_is_internal_or_unavailable_never_a_422,
        );
    }

    #[test]
    fn ledger_contention_reaches_cases() {
        /// Contention on the ledger is a capacity refusal with the same caller fallback as every other:
        /// retry later. It is `unavailable`, and it keeps its detail.
        fn ledger_contention_reaches_the_verb_as_unavailable() {
            let got = budget_err(InvokeError::Refused { code: "unavailable".into(), detail: "ledger busy".into() });
            assert_eq!((got.code, got.status()), ("unavailable", 503), "{got}");
            assert!(got.detail.contains("ledger busy"), "the detail says which capacity: {got}");
        }
        fn message_count_at_the_cap_is_admitted_one_over_is_refused() {
            let listener = Listener::start(ok_reply(
                r#"{"content":[{"type":"text","text":"ok"}],"model":"claude-3-5-sonnet",
                    "stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#,
            ));
            let exec = executor_with(listener.port(), &[]);
            let at_cap: Vec<Message> =
                (0..MAX_MESSAGES).map(|_| Message { role: "user".to_string(), content: "hi".to_string() }).collect();
            assert_eq!(at_cap.len(), MAX_MESSAGES);
            complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(at_cap)).expect("exactly the cap is admitted");

            let listener2 = Listener::start(ok_reply(r#"{}"#));
            let exec2 = executor_with(listener2.port(), &[]);
            let over_cap: Vec<Message> =
                (0..=MAX_MESSAGES).map(|_| Message { role: "user".to_string(), content: "hi".to_string() }).collect();
            assert_eq!(over_cap.len(), MAX_MESSAGES + 1);
            let err = complete(exec2.ctx(), &alice(), &alice(), TEST_VERB, req(over_cap)).expect_err("cap+1 refuses");
            assert_eq!(err.code, LLM_REQUEST_TOO_LARGE);
            assert!(listener2.requests().is_empty(), "a message-count refusal must never reach the network");
        }
        fn request_bytes_at_the_cap_is_admitted_one_over_is_refused() {
            // One message whose serialized JSON request lands EXACTLY at the D3
            // byte cap, and one built to land one byte over — both via the SAME
            // request-builder this module's own `dispatch` uses, so "at the cap"
            // is measured the identical way production measures it.
            let base = build_anthropic_request(
                "claude-3-5-sonnet",
                &req(vec![Message { role: "user".to_string(), content: String::new() }]),
                MAX_OUTPUT_TOKENS,
            )
            .expect("serializes")
            .len();
            assert!(base < MAX_REQUEST_BYTES, "the empty-content baseline must fit under the cap");
            let pad_to_cap = MAX_REQUEST_BYTES - base;

            let listener = Listener::start(ok_reply(
                r#"{"content":[{"type":"text","text":"ok"}],"model":"claude-3-5-sonnet",
                    "stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#,
            ));
            let exec = executor_with(listener.port(), &[]);
            let at_cap = req(vec![Message { role: "user".to_string(), content: "x".repeat(pad_to_cap) }]);
            let body_len =
                build_anthropic_request("claude-3-5-sonnet", &at_cap, MAX_OUTPUT_TOKENS).expect("serializes").len();
            assert_eq!(body_len, MAX_REQUEST_BYTES, "the fixture must land exactly at the cap");
            complete(exec.ctx(), &alice(), &alice(), TEST_VERB, at_cap).expect("exactly the cap is admitted");

            let listener2 = Listener::start(ok_reply(r#"{}"#));
            let exec2 = executor_with(listener2.port(), &[]);
            let over_cap = req(vec![Message { role: "user".to_string(), content: "x".repeat(pad_to_cap + 1) }]);
            let err = complete(exec2.ctx(), &alice(), &alice(), TEST_VERB, over_cap).expect_err("cap+1 refuses");
            assert_eq!(err.code, LLM_REQUEST_TOO_LARGE);
            assert!(listener2.requests().is_empty(), "a byte-cap refusal must never reach the network");
        }
        fn max_output_tokens_is_clamped_to_the_cap_never_raised() {
            let listener = Listener::start(ok_reply(
                r#"{"content":[{"type":"text","text":"ok"}],"model":"claude-3-5-sonnet",
                    "stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#,
            ));
            let exec = executor_with(listener.port(), &[]);
            let mut r = req(one_message());
            r.max_output_tokens = Some(MAX_OUTPUT_TOKENS + 1_000_000);
            complete(exec.ctx(), &alice(), &alice(), TEST_VERB, r).expect("completes, clamped");
            let sent = &listener.requests()[0];
            assert!(
                sent.contains(&format!("\"max_tokens\":{MAX_OUTPUT_TOKENS}")),
                "max_output_tokens must be clamped to the cap, never raised past it: {sent}"
            );
        }
        crate::tests::test_support::run_cases!(
            ledger_contention_reaches_the_verb_as_unavailable,
            message_count_at_the_cap_is_admitted_one_over_is_refused,
            request_bytes_at_the_cap_is_admitted_one_over_is_refused,
            max_output_tokens_is_clamped_to_the_cap_never_raised,
        );
    }

    // ---- (3) model not in allowed; wrong kind ------------------------------

    #[test]
    fn a_model_cases() {
        fn a_model_not_in_allowed_is_refused_before_any_send() {
            let listener = Listener::start(ok_reply(r#"{}"#));
            let exec = executor_with(listener.port(), &[]);
            let mut r = req(one_message());
            r.model = Some("some-other-model".to_string());
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, r).expect_err("must refuse");
            assert_eq!(err.code, LLM_MODEL_NOT_ALLOWED);
            assert!(listener.requests().is_empty());
        }
        fn no_model_requested_and_no_default_is_refused() {
            let listener = Listener::start(ok_reply(r#"{}"#));
            let exec = executor_with(listener.port(), &[("models", "")]);
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect_err("must refuse");
            assert_eq!(err.code, LLM_MODEL_NOT_ALLOWED);
            assert!(listener.requests().is_empty());
        }
        /// Refs restactd#825: an ABSENT `kind` keeps the mismatch code; only a
        /// non-string one takes the invalid-record code.
        fn a_connector_with_no_kind_is_a_kind_mismatch() {
            let listener = Listener::start(ok_reply(r#"{}"#));
            let exec = executor_with(listener.port(), &[("kind", "")]);
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect_err("must refuse");
            assert_eq!(err.code, CONNECTOR_KIND_MISMATCH);
            assert!(listener.requests().is_empty());
        }
        fn a_connector_of_the_wrong_kind_is_refused() {
            let listener = Listener::start(ok_reply(r#"{}"#));
            let exec = executor_with(listener.port(), &[("kind", "http")]);
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect_err("must refuse");
            assert_eq!(err.code, CONNECTOR_KIND_MISMATCH);
            assert!(listener.requests().is_empty());
        }
        crate::tests::test_support::run_cases!(
            a_model_not_in_allowed_is_refused_before_any_send,
            no_model_requested_and_no_default_is_refused,
            a_connector_with_no_kind_is_a_kind_mismatch,
            a_connector_of_the_wrong_kind_is_refused,
        );
    }

    #[test]
    fn a_connector_cases() {
        /// D2's `budget` member is REQUIRED for `llm` — a
        /// connector with none must never reach the stub. This is an admission
        /// check only (presence); the budget plane owns everything past it (reserve/
        /// reconcile/`budget-exhausted`).
        fn a_connector_with_no_budget_is_budget_unconfigured() {
            let listener = Listener::start(ok_reply(r#"{}"#));
            let exec = executor_with(listener.port(), &[("budget", "")]);
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect_err("must refuse");
            assert_eq!(err.code, BUDGET_UNCONFIGURED);
            assert!(listener.requests().is_empty(), "a budget-less llm connector must never reach the network");
        }
        /// A budget root that is not an object path is refused with the record, before any send; the
        /// trailing `/` that `resolve_budget` trims stays accepted.
        fn a_budget_root_that_is_not_an_object_path_is_refused() {
            for root in
                ["ws/1/b seq=9", "ws/1/bud\nforged", "/ws/1/budget", "ws//budget", "ws/../budget", "ws/1:budget", "/"]
            {
                let listener = Listener::start(ok_reply(OK_BODY));
                let exec = executor_with(listener.port(), &[("budget", root)]);
                let err =
                    complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect_err("must refuse");
                assert_eq!(err.code, egress::EGRESS_CONNECTOR_INVALID, "{root:?}: {err}");
                assert!(err.detail.contains("`budget` is not a valid object path"), "{root:?}: {err}");
                assert!(listener.requests().is_empty(), "{root:?} reached the network");
            }
            let listener = Listener::start(ok_reply(OK_BODY));
            let exec = executor_with(listener.port(), &[("budget", "ws/1/budget/")]);
            complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message()))
                .expect("a trailing slash is trimmed");
        }
        /// `record.contains_key("budget")` admits
        /// `budget: ""` — a present-but-empty value clears llm.rs's OWN
        /// admission gate, which checks presence only. The fixture helper's
        /// `extra` convention (`llm_connector`, an empty override value REMOVES
        /// the key) cannot even express this case — the ABSENT case is
        /// [`a_connector_with_no_budget_is_budget_unconfigured`] above, which
        /// removes the key entirely. This test builds the connector directly so
        /// `budget` is genuinely PRESENT with an EMPTY value, and proves the
        /// call still refuses `budget-unconfigured` end to end — not because
        /// llm.rs's own admission check catches it (it does not), but because
        /// the real `budget::resolve_budget` trims and filters an empty
        /// root (`budget.rs:220-223`) before ever reading past it. Per the
        /// ruling: the resolver is ground truth; nothing here
        /// changes it.
        fn a_connector_with_an_empty_budget_value_is_budget_unconfigured() {
            let listener = Listener::start(ok_reply(r#"{}"#));
            let store = Arc::new(MemStore::new());
            let mut connector = llm_connector(listener.port(), &[]);
            connector.insert("budget".to_string(), serde_json::Value::from(String::new()));
            store.put_attrs(CONN, &connector).expect("seed connector");
            store.put_attrs(SECRET, &secret_obj()).expect("seed secret");
            let mut exec = WasmtimeExecutor::new(store).expect("build executor");
            exec.set_egress_config(Arc::new(egress_config()));
            exec.set_secrets_mount_pattern(Some(MOUNT.to_string()));
            exec.set_secrets_backend(Arc::new(FakeSecretsBackend {
                key: SECRET.to_string(),
                value: CREDENTIAL.as_bytes().to_vec(),
            }));
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect_err("must refuse");
            assert_eq!(err.code, budget::BUDGET_UNCONFIGURED);
            assert!(listener.requests().is_empty(), "an empty-string budget value must never reach the network");
        }
        fn an_unregistered_provider_is_refused() {
            // Fix round 1 (I-3): `openai-chat/v1` is not a row in
            // the LLM Providers registry at all — UNREGISTERED, not
            // merely unimplemented — so this must be `egress-connector-invalid`,
            // not `llm-provider-unsupported` (D2's table + the registry's own
            // Notes, both quoted in the fix-round finding).
            let listener = Listener::start(ok_reply(r#"{}"#));
            let exec = executor_with(listener.port(), &[("provider", "openai-chat/v1")]);
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect_err("must refuse");
            // Fix round 1 (I-3), kept over a pre-I-3 assertion during
            // a merge: `openai-chat/v1` is UNREGISTERED at the
            // egress-connector level, not merely provider-unimplemented.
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
        /// `pathPrefixes[0]`'s SHAPE is validated with the
        /// local `llm_path_prefix_ok` — a value that isn't `/`-rooted, or carries
        /// a `?`, a `#`, or a control byte, must never be spliced ahead of the
        /// provider's fixed `/v1/messages`, and must never reach the network
        /// first. The control-byte case is JSON-escaped (`\u0007`) so it survives
        /// `serde_json::from_str` as a genuine 0x07 byte in the parsed string,
        /// rather than being rejected earlier as malformed JSON.
        fn a_malformed_path_prefix_is_refused_before_any_send() {
            let listener = Listener::start(ok_reply(r#"{}"#));
            for bad_json in [r#"["v1/messages"]"#, r#"["/v1?x=1"]"#, r#"["/v1#frag"]"#, r#"["/v1/\u0007bell"]"#] {
                let exec = executor_with(listener.port(), &[("pathPrefixes", bad_json)]);
                let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message()))
                    .expect_err(&format!("{bad_json} must refuse"));
                assert_eq!(err.code, egress::EGRESS_CONNECTOR_INVALID, "for {bad_json}");
            }
            assert!(listener.requests().is_empty(), "a malformed pathPrefixes[0] must never reach the network");
        }
        crate::tests::test_support::run_cases!(
            a_connector_with_no_budget_is_budget_unconfigured,
            a_budget_root_that_is_not_an_object_path_is_refused,
            a_connector_with_an_empty_budget_value_is_budget_unconfigured,
            an_unregistered_provider_is_refused,
            a_malformed_path_prefix_is_refused_before_any_send,
        );
    }

    /// Runs `complete` against a connector with `key` overridden by `value`
    /// (any JSON type) and returns the refusal, asserting nothing was sent.
    fn refusal_for_member(key: &str, value: serde_json::Value) -> egress::EgressError {
        let listener = Listener::start(ok_reply(r#"{}"#));
        let mut rec = llm_connector(listener.port(), &[]);
        rec.insert(key.to_string(), value);
        let exec = executor_over(rec, &[]);
        let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message()))
            .expect_err(&format!("`{key}` stored as a non-string must refuse"));
        assert!(listener.requests().is_empty(), "`{key}`: a refused record must never reach the network");
        err
    }

    #[test]
    fn a_well_formed_path_cases() {
        /// The positive control: a well-formed prefix is still
        /// honored (this is a validation gate, not a de facto ban on the field).
        fn a_well_formed_path_prefix_is_still_honored() {
            let listener = Listener::start(ok_reply(
                r#"{"content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn","model":"claude-3-5-sonnet","usage":{"input_tokens":1,"output_tokens":1}}"#,
            ));
            let exec = executor_with(listener.port(), &[("pathPrefixes", r#"["/proxy/v1"]"#)]);
            let resp = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect("must complete");
            assert_eq!(resp.text, "hi");
            let sent = listener.requests()[0].clone();
            assert!(
                sent.starts_with("POST /proxy/v1/v1/messages"),
                "the prefix must still be spliced ahead of the fixed path: {sent}"
            );
        }
        fn a_typed_connector_carrying_splice_is_refused() {
            let listener = Listener::start(ok_reply(r#"{}"#));
            let exec = executor_with(
                listener.port(),
                &[("splice", r#"{"headers":{"x-api-key":"${secret:ws/1/secrets/key}"}}"#)],
            );
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect_err("must refuse");
            assert_eq!(err.code, egress::EGRESS_CONNECTOR_INVALID);
            assert!(listener.requests().is_empty());
        }
        fn a_connector_with_two_secret_refs_is_refused() {
            let listener = Listener::start(ok_reply(r#"{}"#));
            let exec =
                executor_with(listener.port(), &[("secretRefs", r#"["ws/1/secrets/key","ws/1/secrets/other"]"#)]);
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect_err("must refuse");
            assert_eq!(err.code, egress::EGRESS_CONNECTOR_INVALID);
            assert!(listener.requests().is_empty());
        }
        /// A non-string `pathPrefixes` fails closed instead of reading as "no prefix".
        /// Refs restactd#825
        fn a_non_string_path_prefixes_member_is_refused() {
            for v in [serde_json::json!(["/base"]), serde_json::json!(7)] {
                let err = refusal_for_member("pathPrefixes", v.clone());
                assert_eq!(err.code, egress::EGRESS_CONNECTOR_INVALID, "for {v}");
                assert!(err.detail.contains("`pathPrefixes` is not a string"), "for {v}: {}", err.detail);
                assert!(err.detail.contains("; rule path-prefixes"), "for {v}: {}", err.detail);
            }
        }
        crate::tests::test_support::run_cases!(
            a_well_formed_path_prefix_is_still_honored,
            a_typed_connector_carrying_splice_is_refused,
            a_connector_with_two_secret_refs_is_refused,
            a_non_string_path_prefixes_member_is_refused,
        );
    }

    #[test]
    fn an_unparseable_path_prefixes_cases() {
        /// An unparseable `pathPrefixes` string fails closed instead of reading as "no prefix".
        /// Refs restactd#825
        fn an_unparseable_path_prefixes_member_is_refused() {
            let listener = Listener::start(ok_reply(r#"{}"#));
            let exec = executor_with(listener.port(), &[("pathPrefixes", "not json")]);
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect_err("must refuse");
            assert_eq!(err.code, egress::EGRESS_CONNECTOR_INVALID);
            assert!(err.detail.contains("`pathPrefixes` is not JSON"), "{}", err.detail);
            assert!(listener.requests().is_empty());
        }
        /// Every record member the host reads refuses a non-string stored value.
        /// Refs restactd#825
        fn a_non_string_record_member_is_refused() {
            for key in [
                "models",
                "budget",
                "meterTier",
                "estimateUsdMicrosPerCall",
                "pricing",
                "secretRefs",
                "provider",
                "kind",
            ] {
                for v in [serde_json::json!(1), serde_json::json!({})] {
                    let err = refusal_for_member(key, v.clone());
                    assert_eq!(err.code, egress::EGRESS_CONNECTOR_INVALID, "`{key}` = {v}: {}", err.detail);
                    assert!(err.detail.contains(&format!("`{key}` is not a string")), "`{key}` = {v}: {}", err.detail);
                }
            }
        }
        /// `models` that parses but is not an object, `allowed` that is not an
        /// array, and a non-string `allowed`/`default` entry all refuse instead of
        /// reading as absent or silently dropping the entry.
        /// Refs restactd#832
        fn a_wrongly_shaped_models_member_is_refused() {
            for raw in [
                r#"[]"#,
                r#""claude-3-opus""#,
                r#"7"#,
                r#"null"#,
                r#"{"allowed":"claude-3-opus"}"#,
                r#"{"allowed":{"a":"b"}}"#,
                r#"{"allowed":["claude-3-opus",7]}"#,
                r#"{"allowed":[null]}"#,
                r#"{"default":5,"allowed":["claude-3-opus"]}"#,
            ] {
                let err = refusal_for_member("models", serde_json::json!(raw));
                assert_eq!(err.code, egress::EGRESS_CONNECTOR_INVALID, "{raw}");
                assert!(err.detail.contains("; rule models"), "{raw}: {}", err.detail);
                assert!(err.detail.contains("not a"), "{raw}: {}", err.detail);
            }
        }
        /// `allowed` as a bare string must not read as "no allow-list" (any model):
        /// a request for a model outside the intended list is refused.
        /// Refs restactd#832
        fn a_string_allowed_list_does_not_open_every_model() {
            let listener = Listener::start(ok_reply(r#"{}"#));
            let exec = executor_with(listener.port(), &[("models", r#"{"default":"m","allowed":"m"}"#)]);
            let mut r = req(one_message());
            r.model = Some("other-model".to_string());
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, r).expect_err("must refuse");
            assert_eq!(err.code, egress::EGRESS_CONNECTOR_INVALID, "{}", err.detail);
            assert!(err.detail.contains("; rule models"), "{}", err.detail);
            assert!(listener.requests().is_empty());
        }
        crate::tests::test_support::run_cases!(
            an_unparseable_path_prefixes_member_is_refused,
            a_non_string_record_member_is_refused,
            a_wrongly_shaped_models_member_is_refused,
            a_string_allowed_list_does_not_open_every_model,
        );
    }

    #[test]
    fn a_wrongly_shaped_path_cases() {
        /// `pathPrefixes` that parses but is not an array, is empty, or whose first
        /// entry is not a string refuses (it must not read as "no prefix").
        /// Refs restactd#832
        fn a_wrongly_shaped_path_prefixes_member_is_refused() {
            for (raw, why) in [
                (r#""/base""#, "`pathPrefixes` is not a JSON array"),
                (r#"{"a":"/base"}"#, "`pathPrefixes` is not a JSON array"),
                (r#"7"#, "`pathPrefixes` is not a JSON array"),
                (r#"null"#, "`pathPrefixes` is not a JSON array"),
                (r#"[]"#, "`pathPrefixes` is an empty array"),
                (r#"[7]"#, "a `pathPrefixes` entry is not a string"),
                (r#"[null,"/base"]"#, "a `pathPrefixes` entry is not a string"),
            ] {
                let err = refusal_for_member("pathPrefixes", serde_json::json!(raw));
                assert_eq!(err.code, egress::EGRESS_CONNECTOR_INVALID, "{raw}");
                assert!(err.detail.contains("; rule path-prefixes"), "{raw}: {}", err.detail);
                assert!(err.detail.contains(why), "{raw}: {}", err.detail);
            }
        }
        /// Control for #832: well-shaped `models` and `pathPrefixes` still complete.
        /// Refs restactd#832
        fn well_shaped_models_and_path_prefixes_still_validate() {
            let listener = Listener::start(ok_reply(
                r#"{"content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn","model":"claude-3-5-sonnet","usage":{"input_tokens":1,"output_tokens":1}}"#,
            ));
            let exec = executor_with(listener.port(), &[("pathPrefixes", r#"["/base"]"#)]);
            let resp = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect("must complete");
            assert_eq!(resp.text, "hi");
        }
        /// A non-string `destination` is refused as such, not as "no `destination`
        /// member" (shared `parse_destination`, reached by the typed connector).
        /// Refs restactd#833
        fn a_non_string_destination_is_refused_as_not_a_string() {
            for v in [serde_json::json!(5), serde_json::json!({"host":"localhost","port":"9","tls":"required"})] {
                let err = refusal_for_member("destination", v.clone());
                assert_eq!(err.code, egress::EGRESS_CONNECTOR_INVALID, "for {v}");
                assert!(err.detail.contains("`destination` is not a string"), "for {v}: {}", err.detail);
            }
        }
        /// Control: the unmodified all-string fixture still completes, so the
        /// refusals above are about the member's type and nothing else.
        /// Refs restactd#825
        fn an_all_string_record_still_validates() {
            let listener = Listener::start(ok_reply(
                r#"{"content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn","model":"claude-3-5-sonnet","usage":{"input_tokens":1,"output_tokens":1}}"#,
            ));
            let exec = executor_with(listener.port(), &[]);
            let resp = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect("must complete");
            assert_eq!(resp.text, "hi");
        }
        crate::tests::test_support::run_cases!(
            a_wrongly_shaped_path_prefixes_member_is_refused,
            well_shaped_models_and_path_prefixes_still_validate,
            a_non_string_destination_is_refused_as_not_a_string,
            an_all_string_record_still_validates,
        );
    }

    // ---- the invocation write scope's connector gate (ADR-0187) -----------

    const PUBLIC_READ: &str = r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#;

    /// A scope that binds a frame running as `root`.
    fn tree_scope(root: &Principal) -> crate::write_scope::TreeWriteScope {
        let scope = crate::write_scope::WriteScope::parse_value("\"ws/9\"").expect("a valid scope");
        crate::write_scope::TreeWriteScope::new(Arc::new(scope), root)
    }

    fn complete_scoped(
        exec: &WasmtimeExecutor,
        principal: &Principal,
        scope: Option<&crate::write_scope::TreeWriteScope>,
    ) -> Result<CompletionResponse, LlmError> {
        let account = CostAccount::principal(principal.label());
        complete_for(exec.ctx(), principal, principal, &account, TEST_VERB, req(one_message()), None, scope)
    }

    #[test]
    fn a_scoped_call_cases() {
        /// A connector another owner holds, readable by alice: under a scope rooted at alice the call is `forbidden` with the
        /// fixed sentence, nothing reaches the destination, and no budget reservation is opened.
        fn a_scoped_call_through_another_owners_connector_is_forbidden_before_any_send_or_reservation() {
            let listener = Listener::start(ok_reply(OK_BODY));
            let exec = executor_with(listener.port(), &[("$owner", "bob"), ("$policy", PUBLIC_READ)]);
            let scope = tree_scope(&alice());
            let err = complete_scoped(&exec, &alice(), Some(&scope)).expect_err("another owner's connector is refused");
            assert_eq!((err.code, err.detail.as_str()), ("forbidden", crate::write_scope::CONNECTOR_REFUSAL));
            assert!(!err.detail.contains("bob"), "the refusal names no stored value: {}", err.detail);
            assert!(listener.requests().is_empty(), "nothing was sent to the destination");
            assert_eq!(
                budget_totals(&exec).get("nextLedgerSeq").and_then(Value::as_str),
                Some("1"),
                "no reservation was opened"
            );
            assert!(exec.object_get(&format!("{BUDGET}/ledger/1"), &alice()).is_none(), "no ledger row was written");
        }
        /// A connector the scoping caller owns is called as without a scope.
        fn a_scoped_call_through_the_callers_own_connector_proceeds() {
            let listener = Listener::start(ok_reply(OK_BODY));
            let exec = executor_with(listener.port(), &[]);
            let scope = tree_scope(&alice());
            let resp = complete_scoped(&exec, &alice(), Some(&scope)).expect("the caller's own connector is admitted");
            assert_eq!(resp.text, "hi");
            assert_eq!(listener.requests().len(), 1, "the call reached the destination");
        }
        /// Without a scope the gate is absent: another owner's connector is not refused by it.
        fn an_unscoped_call_through_another_owners_connector_is_not_refused_by_the_gate() {
            let listener = Listener::start(ok_reply(OK_BODY));
            let exec = executor_with(listener.port(), &[("$owner", "bob"), ("$policy", PUBLIC_READ)]);
            let r = complete_scoped(&exec, &alice(), None);
            assert!(!matches!(&r, Err(e) if e.detail == crate::write_scope::CONNECTOR_REFUSAL), "{r:?}");
        }
        /// A caller who may not read the connector gets the connector-read refusal, scoped or not, so the scope
        /// reveals no owner to a non-reader.
        fn a_scoped_non_reader_gets_the_connector_read_refusal_not_an_owner_answer() {
            let listener = Listener::start(ok_reply(OK_BODY));
            let exec = executor_with(listener.port(), &[]);
            let scope = tree_scope(&bob());
            let scoped = complete_scoped(&exec, &bob(), Some(&scope)).expect_err("bob cannot read alice's connector");
            let unscoped = complete_scoped(&exec, &bob(), None).expect_err("bob cannot read alice's connector");
            assert_eq!(scoped.code, egress::EGRESS_DENIED);
            assert!(scoped.detail.contains("connector-read"), "{}", scoped.detail);
            assert_eq!((scoped.code, &scoped.detail), (unscoped.code, &unscoped.detail));
            assert!(listener.requests().is_empty());
        }
        crate::tests::test_support::run_cases!(
            a_scoped_call_through_another_owners_connector_is_forbidden_before_any_send_or_reservation,
            a_scoped_call_through_the_callers_own_connector_proceeds,
            an_unscoped_call_through_another_owners_connector_is_not_refused_by_the_gate,
            a_scoped_non_reader_gets_the_connector_read_refusal_not_an_owner_answer,
        );
    }

    /// `inherited` in a `read` list hands on readers, never the use of a connector or of a secret reference (ADR-0062).
    #[test]
    fn a_reader_through_inherited_alone_calls_no_model() {
        const SEES: &str = r#"{"read":["owner","inherited"],"write":["owner"],"delete":["owner"]}"#;
        const USES: &str = r#"{"read":["owner","inherited","sub:bob"],"write":["owner"],"delete":["owner"]}"#;
        for (what, conn, reference, refusal) in [
            ("the connector", SEES, USES, Some(egress::EGRESS_DENIED)),
            ("the reference", USES, SEES, Some(egress::SECRET_DENIED)),
            ("named in both", USES, USES, None),
        ] {
            let listener = Listener::start(ok_reply(OK_BODY));
            let store: Arc<dyn Store> = Arc::new(MemStore::new());
            let exec = executor_on(store.clone(), llm_connector(listener.port(), &[("$policy", conn)]), &[]);
            let bobs = r#"{"read":["sub:bob"],"inherit":["read"]}"#;
            let folder = BTreeMap::from([("$owner".to_string(), "alice".into()), ("$policy".to_string(), bobs.into())]);
            store.put_attrs("ws/1", &folder).expect("seed folder");
            let mut secret = secret_obj();
            secret.insert("$policy".to_string(), reference.into());
            store.put_attrs(SECRET, &secret).expect("seed secret");
            for path in [CONN, SECRET] {
                let read = exec.ctx().read_object_checked(path, &bob()).expect("read");
                assert!(read.is_some(), "{what}: control: bob reads {path}");
            }
            let r = complete(exec.ctx(), &bob(), &bob(), TEST_VERB, req(one_message()));
            assert_eq!(r.as_ref().err().map(|e| e.code), refusal, "{what}: {r:?}");
            assert_eq!(listener.requests().len(), usize::from(refusal.is_none()), "{what}");
        }
    }

    /// The calling frame's time ran out while its secret was looked up: nothing is sent, and the reservation is given back.
    #[test]
    fn a_model_call_past_its_deadline_is_not_sent() {
        let listener = Listener::start(ok_reply(OK_BODY));
        let exec = executor_with(listener.port(), &[("meterTier", "1"), ("estimateUsdMicrosPerCall", "500")]);
        let who = alice();
        let account = CostAccount::principal("alice");
        let over = Some(std::time::Instant::now());
        let err = complete_for(exec.ctx(), &who, &who, &account, TEST_VERB, req(one_message()), over, None)
            .expect_err("the frame's time is over");
        assert_eq!(err.code, "unavailable");
        assert!(err.detail.contains("rule deadline"), "another rule refused the call");
        assert!(listener.requests().is_empty(), "nothing was sent");
        let totals = budget_totals(&exec);
        assert_eq!(totals.get("spentUsdMicros").and_then(Value::as_str).unwrap_or("0"), "0", "{totals:?}");
    }

    /// An embedder's lookup stands in for the mount and the backend (ADR-0087): it gets the connector as the use, and each
    /// refusal stops the call before the network.
    #[test]
    fn a_model_call_takes_its_credential_from_an_embedders_lookup() {
        use crate::secret_lookup::{SecretLookup, SecretRefusal, SecretRequest, SecretUse};
        struct Fixed(Option<SecretRefusal>);
        impl SecretLookup for Fixed {
            fn lookup(&self, request: &SecretRequest<'_>) -> Result<crate::secrets::SecretValue, SecretRefusal> {
                assert_eq!((request.name, request.principal.subject.as_deref()), (SECRET, Some("alice")));
                assert_eq!(request.usage, SecretUse::Connector { path: CONN });
                self.0.map_or(Ok(CREDENTIAL.to_string().into()), Err)
            }
        }
        for (answer, code) in [
            (None, None),
            (Some(SecretRefusal::Denied), Some(egress::SECRET_DENIED)),
            (Some(SecretRefusal::NotBound), Some(egress::SECRET_NOT_BOUND)),
            (Some(SecretRefusal::NoValue), Some(egress::SECRET_UNRESOLVABLE)),
            (Some(SecretRefusal::Failed), Some(egress::SECRET_UNRESOLVABLE)),
        ] {
            let listener = Listener::start(ok_reply(OK_BODY));
            let store: Arc<dyn Store> = Arc::new(MemStore::new());
            seed(store.as_ref(), &llm_connector(listener.port(), &[]), &[]);
            store.delete_attrs(SECRET).expect("this host stores no secret");
            let mut exec = WasmtimeExecutor::new(store).expect("build executor");
            exec.set_egress_config(Arc::new(egress_config()));
            exec.set_secret_lookup(Arc::new(Fixed(answer)));
            let r = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message()));
            assert_eq!(r.as_ref().err().map(|e| e.code), code, "{answer:?}: {r:?}");
            let sent = listener.requests();
            assert_eq!(sent.len(), usize::from(code.is_none()), "{answer:?}");
            assert!(sent.iter().all(|s| s.contains(CREDENTIAL)), "{answer:?}");
        }
    }

    #[test]
    fn a_scoped_anonymous_call_cases() {
        /// A scoped anonymous-rooted tree admits no owner; the anonymous refusal comes first, so the answer is unchanged.
        fn a_scoped_anonymous_call_keeps_the_anonymous_refusal() {
            let listener = Listener::start(ok_reply(OK_BODY));
            let exec = executor_with(listener.port(), &[]);
            let anon = Principal::default();
            let scope = tree_scope(&anon);
            let err = complete_scoped(&exec, &anon, Some(&scope)).expect_err("anonymous is refused");
            assert!(err.detail.contains("rule anonymous"), "{}", err.detail);
        }
        fn a_provider_5xx_is_llm_upstream_error_with_a_bounded_excerpt() {
            // M-1: the fixture must actually EXCEED `parse_anthropic_response`'s
            // `EXCERPT_LEN` (512) for this test to tell a bounded excerpt apart
            // from an unbounded one — a ~55-byte body (the previous fixture)
            // can't, since it fits under the cap either way (mutation M6,
            // `EXCERPT_LEN` -> `usize::MAX`, left it green).
            let padding = "x".repeat(600);
            let body =
                format!(r#"{{"error":{{"type":"api_error","message":"overloaded {padding} TAIL-MARKER-END"}}}}"#);
            assert!(body.len() > 512, "fixture must exceed the excerpt bound to test it: {}", body.len());
            let listener = Listener::start(status_reply(500, "Internal Server Error", &body));
            let exec = executor_with(listener.port(), &[]);
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect_err("5xx refuses");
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
        fn a_provider_4xx_is_llm_upstream_error() {
            let listener = Listener::start(status_reply(
                429,
                "Too Many Requests",
                r#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#,
            ));
            let exec = executor_with(listener.port(), &[]);
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect_err("4xx refuses");
            assert_eq!(err.code, LLM_UPSTREAM_ERROR);
        }
        fn a_non_json_response_body_is_llm_upstream_error() {
            let listener = Listener::start(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 9\r\n\r\nnot json!".to_vec(),
            );
            let exec = executor_with(listener.port(), &[]);
            let err =
                complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect_err("bad JSON refuses");
            assert_eq!(err.code, LLM_UPSTREAM_ERROR, "{err:?}");
        }
        crate::tests::test_support::run_cases!(
            a_scoped_anonymous_call_keeps_the_anonymous_refusal,
            a_provider_5xx_is_llm_upstream_error_with_a_bounded_excerpt,
            a_provider_4xx_is_llm_upstream_error,
            a_non_json_response_body_is_llm_upstream_error,
        );
    }

    // ---- (8) response bounded at the D6 cap --------------------------------

    #[test]
    fn a_response_cases() {
        fn a_response_over_the_response_byte_ceiling_is_truncated_and_refused() {
            let big = "y".repeat(200);
            let body = format!(
                r#"{{"content":[{{"type":"text","text":"{big}"}}],"model":"claude-3-5-sonnet","stop_reason":"end_turn","usage":{{"input_tokens":1,"output_tokens":1}}}}"#
            );
            let listener = Listener::start(ok_reply(&body));
            let store = Arc::new(MemStore::new());
            store.put_attrs(CONN, &llm_connector(listener.port(), &[])).expect("seed connector");
            store.put_attrs(SECRET, &secret_obj()).expect("seed secret");
            store.put_attrs(&format!("{BUDGET}/state"), &budget_state()).expect("seed budget state");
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
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message()))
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
            assert!(out.dropped_content, "a tool_use block left out of text must be reported as dropped content");
            assert_eq!(out.stop_reason, "max-tokens");
            assert_eq!(out.usage.input_tokens, 5);
            assert_eq!(out.usage.output_tokens, 7);
            assert_eq!(out.usage.cache_read_tokens, 2);
        }
        fn text_only_response_does_not_report_dropped_content() {
            let body = br#"{"content":[{"type":"text","text":"a"},{"type":"text","text":"b"}],"model":"m",
                "stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#;
            let resp = MediatedResponse {
                status: 200,
                headers: vec![],
                body: body.to_vec(),
                truncated: false,
                metering: Default::default(),
            };
            let out = parse_anthropic_response(resp, None).expect("parses");
            assert_eq!(out.text, "ab");
            assert!(!out.dropped_content, "nothing was left out of text");
        }
        fn response_of_only_non_text_blocks_has_empty_text_and_dropped_content() {
            let body = br#"{"content":[{"type":"tool_use","id":"x","name":"n","input":{}}],"model":"m",
                "stop_reason":"tool_use","usage":{"input_tokens":1,"output_tokens":1}}"#;
            let resp = MediatedResponse {
                status: 200,
                headers: vec![],
                body: body.to_vec(),
                truncated: false,
                metering: Default::default(),
            };
            let out = parse_anthropic_response(resp, None).expect("parses");
            assert_eq!(out.text, "");
            assert!(out.dropped_content, "an empty text must be distinguishable from an empty-but-complete one");
            assert_eq!(out.stop_reason, "other", "dropped content does not change stop-reason normalization");
        }
        fn thinking_and_malformed_text_blocks_report_dropped_content() {
            for content in [
                r#"[{"type":"thinking","thinking":"t","signature":"s"},{"type":"text","text":"a"}]"#,
                r#"[{"type":"text","text":"a"},{"type":"text"}]"#,
                r#"[{"type":"text","text":"a"},"not an object"]"#,
            ] {
                let body = format!(
                    r#"{{"content":{content},"model":"m","stop_reason":"end_turn","usage":{{"input_tokens":1,"output_tokens":1}}}}"#
                );
                let resp = MediatedResponse {
                    status: 200,
                    headers: vec![],
                    body: body.into_bytes(),
                    truncated: false,
                    metering: Default::default(),
                };
                let out = parse_anthropic_response(resp, None).expect("parses");
                assert_eq!(out.text, "a", "{content}");
                assert!(out.dropped_content, "{content}");
            }
        }
        fn a_content_member_that_is_not_a_list_reports_dropped_content() {
            for content in [r#""a""#, r#"{"type":"text","text":"a"}"#] {
                let body = format!(
                    r#"{{"content":{content},"model":"m","stop_reason":"end_turn","usage":{{"input_tokens":1,"output_tokens":1}}}}"#
                );
                let resp = MediatedResponse {
                    status: 200,
                    headers: vec![],
                    body: body.into_bytes(),
                    truncated: false,
                    metering: Default::default(),
                };
                let out = parse_anthropic_response(resp, None).expect("parses");
                assert_eq!(out.text, "", "{content}");
                assert!(out.dropped_content, "{content}");
            }
        }
        fn empty_content_array_does_not_report_dropped_content() {
            let body =
                br#"{"content":[],"model":"m","stop_reason":"end_turn","usage":{"input_tokens":0,"output_tokens":0}}"#;
            let resp = MediatedResponse {
                status: 200,
                headers: vec![],
                body: body.to_vec(),
                truncated: false,
                metering: Default::default(),
            };
            let out = parse_anthropic_response(resp, None).expect("parses");
            assert!(!out.dropped_content, "no block was left out");
        }
        fn cache_read_tokens_absent_defaults_to_zero() {
            let body = br#"{"content":[{"type":"text","text":"x"}],"model":"m","stop_reason":"end_turn",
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
        fn unrecognized_stop_reason_maps_to_other() {
            let body =
                br#"{"content":[],"model":"m","stop_reason":"tool_use","usage":{"input_tokens":0,"output_tokens":0}}"#;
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
        crate::tests::test_support::run_cases!(
            a_response_over_the_response_byte_ceiling_is_truncated_and_refused,
            stop_reason_and_usage_and_text_block_filtering,
            text_only_response_does_not_report_dropped_content,
            response_of_only_non_text_blocks_has_empty_text_and_dropped_content,
            thinking_and_malformed_text_blocks_report_dropped_content,
            a_content_member_that_is_not_a_list_reports_dropped_content,
            empty_content_array_does_not_report_dropped_content,
            cache_read_tokens_absent_defaults_to_zero,
            unrecognized_stop_reason_maps_to_other,
        );
    }

    // ---- the `llm-audit:` line names the budget and the reservation seq ----

    /// Runs `f` with the DEFAULT `RESTACT_LOG` filter and the REAL stderr formatter
    /// installed for this thread, and returns `f`'s result with the single `llm-audit:`
    /// line it wrote. Driving a whole `complete` call keeps these tests independent of
    /// how the line is assembled internally.
    fn capture_audit_line<T>(f: impl FnOnce() -> T) -> (T, String) {
        #[derive(Clone)]
        struct CaptureWriter(Arc<Mutex<Vec<u8>>>);
        impl Write for CaptureWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().expect("buf mutex").extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        use tracing_subscriber::layer::SubscriberExt as _;
        use tracing_subscriber::EnvFilter;

        let buf = Arc::new(Mutex::new(Vec::new()));
        let make_writer = {
            let buf = buf.clone();
            move || CaptureWriter(buf.clone())
        };
        let filter = EnvFilter::try_new(crate::telemetry::DEFAULT_LOG_FILTER).expect("DEFAULT_LOG_FILTER must parse");
        let layer = tracing_subscriber::fmt::layer()
            .event_format(crate::telemetry::StderrFormat { json: false })
            .with_writer(make_writer);
        let subscriber = tracing_subscriber::registry().with(filter).with(layer);
        // restact#888: keep the callsite registry in many-dispatcher mode so another
        // thread cannot cache `Interest::never` for the audit callsite.
        crate::telemetry::test_capture::keep_callsite_registry_in_many_mode();
        let out = tracing::subscriber::with_default(subscriber, || {
            tracing::callsite::rebuild_interest_cache();
            f()
        });
        let text = String::from_utf8(buf.lock().expect("buf mutex").clone()).expect("utf8");
        let lines: Vec<&str> = text.lines().filter(|l| l.starts_with("llm-audit: ")).collect();
        assert_eq!(lines.len(), 1, "exactly one llm-audit line per call; captured: {text:?}");
        (out, lines[0].to_string())
    }

    /// The figures of an audit line for a call the provider reported nothing on and nothing was billed for.
    const NO_FIGURES: &str = "input_tokens=- output_tokens=- cache_read_tokens=- usd_micros=- estimate=-";

    /// The whitespace-separated `key=value` tokens of an audit line, in order.
    fn audit_fields(line: &str) -> Vec<&str> {
        line.split(' ').skip(1).collect()
    }

    #[test]
    fn a_nan_temperature_cases() {
        fn a_nan_temperature_is_refused_before_serialization() {
            let mut r = req(one_message());
            r.temperature = Some(f32::NAN);
            let err = build_anthropic_request("m", &r, MAX_OUTPUT_TOKENS).expect_err("NaN refuses");
            assert_eq!(err.code, "invalid-input");
        }
        fn a_role_other_than_user_or_assistant_is_refused_before_any_send() {
            let listener = Listener::start(ok_reply(r#"{}"#));
            let exec = executor_with(listener.port(), &[]);
            for bad in ["system", "tool", "", "User"] {
                let mut r = req(one_message());
                r.messages[0].role = bad.to_string();
                let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, r).expect_err("bad role refuses");
                assert_eq!(err.code, "invalid-input", "{bad:?}");
                assert!(err.detail.contains("messages[0].role"), "{bad:?}: {}", err.detail);
            }
            assert!(listener.requests().is_empty(), "a refused role must never reach the provider");
            let mut r = req(one_message());
            r.messages[0].role = "assistant".to_string();
            assert!(build_anthropic_request("m", &r, MAX_OUTPUT_TOKENS).is_ok());
        }
        /// A budgeted, completed call names the budget root and the seq of the ledger row it
        /// wrote, so an operator joins `<budget>/ledger/<seq>` to the line that carries the
        /// real principal. Two calls prove the seq is the call's own, not a constant.
        fn audit_line_names_the_budget_and_the_seq_of_the_ledger_row_the_call_wrote() {
            let listener = Listener::start_n(ok_reply(OK_BODY), 2);
            let exec = executor_with(listener.port(), &[]);
            for expected_seq in 1..=2u128 {
                let (result, line) =
                    capture_audit_line(|| complete(exec.ctx(), &alice(), &bob(), TEST_VERB, req(one_message())));
                result.expect("the call completes");
                assert_eq!(listener.requests().len() as u128, expected_seq, "the call reached the stub");
                let row = budget_row(&exec, expected_seq);
                assert_eq!(
                    row.str_of("principal"),
                    Some(exec_pw(&exec, "alice", "bob").as_str()),
                    "the row the line must join to carries the budget owner's id for bob, not bob"
                );
                assert!(line.contains(" invoker=bob "), "the line names the real billed principal: {line}");
                assert!(line.contains(&format!(" budget={BUDGET} ")), "{line}");
                assert!(line.contains(&format!(" seq={expected_seq} ")), "{line}");
                // The new fields are additive: the existing ones keep their names and order,
                // and `ts=` stays last.
                let names: Vec<&str> = audit_fields(&line).iter().map(|t| t.split('=').next().unwrap_or("")).collect();
                let pos = |n: &str| names.iter().position(|x| *x == n).unwrap_or(usize::MAX);
                assert!(
                    pos("connector") < pos("principal")
                        && pos("principal") < pos("invoker")
                        && pos("invoker") < pos("provider")
                        && pos("provider") < pos("model")
                        && pos("model") < pos("outcome")
                        && pos("outcome") < pos("status")
                        && pos("status") < pos("ts"),
                    "existing fields keep their order: {line}"
                );
                // The new fields sit between `model=` and `outcome=`.
                assert!(
                    pos("model") < pos("budget") && pos("budget") < pos("seq") && pos("seq") < pos("outcome"),
                    "budget= and seq= sit between model= and outcome=: {line}"
                );
                assert_eq!(names.last(), Some(&"ts"), "ts= stays last: {line}");
                assert_eq!(line.lines().count(), 1, "one line: {line:?}");
                assert!(!line.contains(CREDENTIAL), "{line}");
            }
        }
        /// A call that reserved and then failed before the first byte was sent (the secret
        /// does not resolve) RELEASES its reservation; the line is still written and still
        /// names the budget and the released reservation's seq.
        fn audit_line_names_the_budget_and_seq_of_a_reservation_released_before_send() {
            let listener = Listener::start(ok_reply(OK_BODY));
            // The connector names a secret the backend does not hold, so resolution fails
            // AFTER the reservation was taken.
            let exec = executor_with(listener.port(), &[("secretRefs", r#"["ws/1/secrets/absent"]"#)]);
            let (result, line) =
                capture_audit_line(|| complete(exec.ctx(), &alice(), &bob(), TEST_VERB, req(one_message())));
            let err = result.expect_err("an unresolvable secret refuses");
            assert!(listener.requests().is_empty(), "nothing reached the network: {err}");
            // The intercept fired: a reservation existed and was released, so a ledger row
            // is there for the line to join to.
            let row = budget_row(&exec, 1);
            assert_eq!(
                row.str_of("principal"),
                Some(exec_pw(&exec, "alice", "bob").as_str()),
                "the released reservation's row"
            );
            assert!(line.contains(&format!(" budget={BUDGET} ")), "{line}");
            assert!(line.contains(" seq=1 "), "{line}");
            assert!(line.contains(&format!(" outcome={} ", err.code)), "{line}");
            assert!(line.contains(&format!(" status=- kind=llm meter_tier=0 {NO_FIGURES} ts=")), "{line}");
        }
        crate::tests::test_support::run_cases!(
            a_nan_temperature_is_refused_before_serialization,
            a_role_other_than_user_or_assistant_is_refused_before_any_send,
            audit_line_names_the_budget_and_the_seq_of_the_ledger_row_the_call_wrote,
            audit_line_names_the_budget_and_seq_of_a_reservation_released_before_send,
        );
    }

    #[test]
    fn audit_line_cases() {
        /// No budget, or a failure before any reservation exists, reads `-` for both fields.
        fn audit_line_reads_dash_for_budget_and_seq_when_no_reservation_was_made() {
            // (a) the connector carries no budget.
            let listener = Listener::start(ok_reply(OK_BODY));
            let exec = executor_with(listener.port(), &[("budget", "")]);
            let (result, line) =
                capture_audit_line(|| complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())));
            assert_eq!(result.expect_err("no budget").code, budget::BUDGET_UNCONFIGURED);
            assert!(line.contains(" budget=- seq=- "), "{line}");

            // (b) the budget is configured but its state is owned by someone else, so the
            // resolve fails before a reservation exists.
            let exec = executor_with_budget(listener.port(), &[], &[("$owner", "bob")]);
            let (result, line) =
                capture_audit_line(|| complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())));
            assert_eq!(result.expect_err("owner mismatch").code, budget::BUDGET_UNCONFIGURED);
            assert!(line.contains(" budget=- seq=- "), "{line}");

            // (c) the reserve itself is refused at the ceiling: no reservation was made.
            let exec = executor_with_budget(listener.port(), &[], &[("ceilingCalls", "1")]);
            complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message()))
                .expect("the first call is admitted");
            let (result, line) =
                capture_audit_line(|| complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())));
            assert_eq!(result.expect_err("over the ceiling").code, budget::BUDGET_EXHAUSTED);
            assert!(line.contains(" budget=- seq=- "), "{line}");
            assert_eq!(listener.requests().len(), 1, "only the first call of (c) reached the stub");
        }
        fn ok_line_with_budget(root: &str) -> String {
            let ok = Ok(MediatedResponse {
                status: 200,
                headers: vec![],
                body: b"{}".to_vec(),
                truncated: false,
                metering: Default::default(),
            });
            audit_line(CONN, &alice(), &alice(), None, Some((root, 1)), audit_result(&ok), &AuditMeter::default())
        }
        /// A record with such a budget root is refused, but the line keeps its own escape: a newline
        /// in the root must not split or forge a record.
        fn audit_line_escapes_a_control_byte_in_the_budget_path() {
            let line = ok_line_with_budget("ws/1/bud\nforged");
            assert!(line.contains(r" budget=ws/1/bud\x0aforged seq=1 "), "the newline is hex-escaped: {line:?}");
            assert!(!line.contains('\n'), "{line:?}");
        }
        /// A space in the root must not open a second `seq=` or `outcome=` token on the line.
        fn audit_line_budget_path_with_spaces_cannot_forge_a_field() {
            let line = ok_line_with_budget("ws/1/b seq=9 outcome=ok");
            assert_eq!(token_count(&line, "seq="), 1, "one seq= token: {line}");
            assert_eq!(token_count(&line, "outcome="), 1, "one outcome= token: {line}");
            assert!(
                line.contains(r" budget=ws/1/b\x20seq=9\x20outcome=ok seq=1 outcome=ok "),
                "the path appears escaped, then the real fields: {line}"
            );
        }
        /// A connector path the call refuses (it is not an object path) is still audited, and
        /// the caller chose its bytes: a space in it must not open a second `principal=` token.
        fn audit_line_refused_connector_path_with_spaces_cannot_forge_a_field() {
            let listener = Listener::start(ok_reply(OK_BODY));
            let exec = executor_with(listener.port(), &[]);
            let mut request = req(one_message());
            request.connector = "ws/1/c principal=x".to_string();
            let (result, line) = capture_audit_line(|| complete(exec.ctx(), &alice(), &alice(), TEST_VERB, request));
            let err = result.expect_err("a connector path with a space is refused");
            assert_eq!(err.code, egress::EGRESS_CONNECTOR_INVALID, "{err}");
            assert_eq!(token_count(&line, "principal="), 1, "one principal= token: {line}");
            assert!(
                line.contains(r" connector=ws/1/c\x20principal=x principal=alice "),
                "the connector appears escaped: {line}"
            );
        }
        crate::tests::test_support::run_cases!(
            audit_line_reads_dash_for_budget_and_seq_when_no_reservation_was_made,
            audit_line_escapes_a_control_byte_in_the_budget_path,
            audit_line_budget_path_with_spaces_cannot_forge_a_field,
            audit_line_refused_connector_path_with_spaces_cannot_forge_a_field,
        );
    }

    /// The count of `key=` tokens on an audit line's whitespace split.
    fn token_count(line: &str, key: &str) -> usize {
        audit_fields(line).iter().filter(|t| t.starts_with(key)).count()
    }

    const FORGING_MODEL: &str = "m budget=ws/9/victim seq=42 outcome=ok status=200";

    #[test]
    fn audit_line_model_with_spaces_cannot_cases() {
        /// The model is the guest's own string and is printed on every exit, including the
        /// `models.allowed` refusal: it must not open a second `budget=`, `seq=`, `outcome=` or
        /// `status=` token.
        fn audit_line_model_with_spaces_cannot_forge_a_field_on_a_refused_call() {
            let listener = Listener::start(ok_reply(OK_BODY));
            let exec = executor_with(listener.port(), &[]);
            let mut request = req(one_message());
            request.model = Some(FORGING_MODEL.to_string());
            let (result, line) = capture_audit_line(|| complete(exec.ctx(), &alice(), &alice(), TEST_VERB, request));
            assert_eq!(result.expect_err("the model is not allowed").code, LLM_MODEL_NOT_ALLOWED);
            assert!(line.contains(&format!(" status=- kind=llm meter_tier=0 {NO_FIGURES} ts=")), "{line}");
            for key in ["budget=", "seq=", "outcome=", "status="] {
                assert_eq!(token_count(&line, key), 1, "one {key} token: {line}");
            }
            assert!(
                line.contains(r" model=m\x20budget=ws/9/victim\x20seq=42\x20outcome=ok\x20status=200 "),
                "the model appears escaped: {line}"
            );
        }
        /// Without `models.allowed` the forging model reaches a real, reserved call, and must not
        /// shadow that call's own `budget=` and `seq=`.
        fn audit_line_model_with_spaces_cannot_forge_a_field_on_a_real_call() {
            let listener = Listener::start(ok_reply(OK_BODY));
            let exec = executor_with(listener.port(), &[("models", r#"{"default":"claude-3-5-sonnet"}"#)]);
            let mut request = req(one_message());
            request.model = Some(FORGING_MODEL.to_string());
            let (result, line) = capture_audit_line(|| complete(exec.ctx(), &alice(), &alice(), TEST_VERB, request));
            result.expect("the call completes");
            for key in ["budget=", "seq=", "outcome=", "status="] {
                assert_eq!(token_count(&line, key), 1, "one {key} token: {line}");
            }
            assert!(line.contains(&format!(" budget={BUDGET} seq=1 outcome=ok status=200 ")), "{line}");
        }
        /// A subject may hold a space (an HS256 subject is exempt from the external-subject
        /// rules), and `principal=` precedes `budget=`/`seq=`: it must not open a second token.
        fn audit_line_principal_with_a_space_cannot_forge_a_field() {
            let listener = Listener::start(ok_reply(OK_BODY));
            let exec = executor_with(listener.port(), &[]);
            let odd = Principal { subject: Some("al seq=9 outcome=ok".into()), ..Default::default() };
            let (result, line) = capture_audit_line(|| complete(exec.ctx(), &odd, &odd, TEST_VERB, req(one_message())));
            assert!(result.is_err(), "the subject holds no use-grant on the owner-only connector");
            assert!(line.contains(&format!(" status=- kind=- meter_tier=- {NO_FIGURES} ts=")), "{line}");
            for key in ["principal=", "seq=", "outcome="] {
                assert_eq!(token_count(&line, key), 1, "one {key} token: {line}");
            }
            assert!(
                line.contains(r" principal=al\x20seq=9\x20outcome=ok invoker=al\x20seq=9\x20outcome=ok provider="),
                "the principal appears escaped: {line}"
            );
        }
        /// A failure after the send still prints the budget and the seq of the reservation the
        /// call held.
        fn audit_line_names_the_budget_and_seq_of_a_call_that_failed_after_the_send() {
            let listener = Listener::start(status_reply(500, "Internal Server Error", "{}"));
            let exec = executor_with(listener.port(), &[]);
            let (result, line) =
                capture_audit_line(|| complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())));
            assert!(result.is_err(), "the provider answered 500");
            assert_eq!(listener.requests().len(), 1, "the request left the host");
            assert!(line.contains(&format!(" budget={BUDGET} seq=1 ")), "{line}");
        }
        crate::tests::test_support::run_cases!(
            audit_line_model_with_spaces_cannot_forge_a_field_on_a_refused_call,
            audit_line_model_with_spaces_cannot_forge_a_field_on_a_real_call,
            audit_line_principal_with_a_space_cannot_forge_a_field,
            audit_line_names_the_budget_and_seq_of_a_call_that_failed_after_the_send,
        );
    }

    // ---- (D6) the budget plane, end to end through a real stub -------------
    // ---- (ADR-0095 D6) -----------------------------------

    fn budget_row(exec: &WasmtimeExecutor, seq: u128) -> crate::store::Attrs {
        exec.object_get(&format!("{BUDGET}/ledger/{seq}"), &alice()).expect("ledger row exists")
    }

    fn budget_totals(exec: &WasmtimeExecutor) -> Value {
        let attrs = exec.object_get(&format!("{BUDGET}/state"), &alice()).expect("state readable");
        serde_json::from_str(attrs.str_of("totals").expect("totals present")).expect("totals parses")
    }

    #[test]
    fn d6_budget_unconfigured_cases() {
        /// A connector with no `budget` at all refuses `budget-unconfigured`
        /// BEFORE ever reaching the network — the credential is never touched.
        fn d6_budget_unconfigured_never_touches_the_credential() {
            let listener = Listener::start(ok_reply(
                r#"{"content":[],"model":"m","stop_reason":"end_turn","usage":{"input_tokens":0,"output_tokens":0}}"#,
            ));
            let exec = executor_with(listener.port(), &[("budget", "")]);
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message()))
                .expect_err("no budget configured");
            assert_eq!(err.code, budget::BUDGET_UNCONFIGURED);
            assert!(listener.requests().is_empty(), "the stub was never contacted");
        }
        /// The root's `ceilingCalls` refuses the SECOND call once the first has
        /// landed — the refusal itself never reaches the network.
        fn d6_root_call_ceiling_refuses_the_second_call() {
            let listener = Listener::start(ok_reply(
                r#"{"content":[],"model":"claude-3-5-sonnet","stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#,
            ));
            let exec = executor_with_budget(listener.port(), &[], &[("ceilingCalls", "1")]);
            complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message()))
                .expect("the first call is admitted");
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message()))
                .expect_err("the second call exceeds ceilingCalls");
            assert_eq!(err.code, budget::BUDGET_EXHAUSTED);
            assert_eq!(listener.requests().len(), 1, "only the first call ever reached the network");
        }
        /// A root already within `estimate` of `ceilingUsdMicros` refuses BEFORE
        /// dispatch — proven with the ceiling pre-exhausted so no network call is
        /// even attempted, and the stub confirms it was never contacted.
        fn d6_root_usd_ceiling_refuses_before_dispatch() {
            let listener = Listener::start(ok_reply(
                r#"{"content":[],"model":"claude-3-5-sonnet","stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#,
            ));
            let exec = executor_with_budget(
                listener.port(),
                &[("meterTier", "1"), ("estimateUsdMicrosPerCall", "200")],
                &[
                    ("ceilingUsdMicros", "1000"),
                    ("totals", r#"{"periodStart":"0","nextLedgerSeq":"1","spentUsdMicros":"900"}"#),
                ],
            );
            let err =
                complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect_err("900 + 200 > 1000");
            assert_eq!(err.code, budget::BUDGET_EXHAUSTED);
            assert!(listener.requests().is_empty(), "the stub was never contacted");
        }
        /// A per-subject `subCeilings` entry refuses the SUBJECT's own call while
        /// the root has ample headroom — and demonstrates D6.5 in the same test:
        /// the connector is read (the use-grant) as `alice` (its owner), but the
        /// BILLED principal is `bob`, so `bob`'s own sub-ceiling — not alice's
        /// headroom — is what refuses.
        fn d6_subject_sub_ceiling_refuses_while_root_has_headroom() {
            let listener = Listener::start(ok_reply(
                r#"{"content":[],"model":"claude-3-5-sonnet","stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#,
            ));
            // A ceiling names the budget owner's id for bob, the value its own verbs read from `subject()`.
            let store: Arc<dyn Store> = Arc::new(MemStore::new());
            let bob_id = pw(&identity_key(store.as_ref()), "alice", "bob");
            let ceilings = format!(r#"{{"{bob_id}":{{"ceilingUsdMicros":"500"}}}}"#);
            let exec = executor_on(
                store,
                llm_connector(listener.port(), &[("meterTier", "1"), ("estimateUsdMicrosPerCall", "600")]),
                &[("subCeilings", ceilings.as_str())],
            );
            let err = complete(exec.ctx(), &alice(), &bob(), TEST_VERB, req(one_message()))
                .expect_err("bob's own sub-ceiling (500) refuses a 600 estimate");
            assert_eq!(err.code, budget::BUDGET_EXHAUSTED);
            assert!(listener.requests().is_empty(), "the stub was never contacted");
        }
        crate::tests::test_support::run_cases!(
            d6_budget_unconfigured_never_touches_the_credential,
            d6_root_call_ceiling_refuses_the_second_call,
            d6_root_usd_ceiling_refuses_before_dispatch,
            d6_subject_sub_ceiling_refuses_while_root_has_headroom,
        );
    }

    const OK_BODY: &str = r#"{"content":[{"type":"text","text":"hi"}],"model":"claude-3-5-sonnet","stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#;

    /// [`executor_with`] with ADR-0094 D6 egress-call cap `cap` installed.
    fn executor_with_egress_cap(port: u16, cap: u64) -> Arc<WasmtimeExecutor> {
        let mut exec = executor_with(port, &[]);
        Arc::get_mut(&mut exec).expect("sole owner of the fresh executor").set_egress_quota_caps(Some(cap), None, None);
        exec
    }

    #[test]
    fn d6_5_billed_principal_cases() {
        /// D6.5, standalone: the connector's use-grant is evaluated for the
        /// ACTING principal (`alice`, the connector's owner), but the ledger row
        /// and `bySubject` entry the call bills are the BILLED principal's
        /// (`bob`) — never alice's, even though alice is who read the connector.
        fn d6_5_billed_principal_is_the_real_caller_not_the_acting_one() {
            let listener = Listener::start(ok_reply(OK_BODY));
            let exec = executor_with(listener.port(), &[]);
            complete(exec.ctx(), &alice(), &bob(), TEST_VERB, req(one_message())).expect("completes");
            // The budget is alice's, so its key for bob is what alice's own verb reads for bob. Under
            // `runs_as=owner` the acting principal is alice too, and the key must still come from the invoker.
            let bob_id = exec_pw(&exec, "alice", "bob");
            let alice_id = exec_pw(&exec, "alice", "alice");
            assert_eq!(budget_row(&exec, 1).str_of("principal"), Some(bob_id.as_str()));
            let totals = budget_totals(&exec);
            let by_subject = totals.get("bySubject").and_then(Value::as_object).expect("bySubject");
            assert_eq!(
                by_subject.get(&bob_id).and_then(|e| e.get("calls")).and_then(Value::as_str),
                Some("1"),
                "bob (the billed principal) was charged under his id for the owner: {by_subject:?}"
            );
            assert!(!by_subject.contains_key(&alice_id), "alice (the acting principal) was never charged");
            assert!(
                !by_subject.contains_key("alice") && !by_subject.contains_key("bob"),
                "no raw subject: {by_subject:?}"
            );
        }
        /// Billing rule (ADR-0044 rule 4, ADR-0095 D6.5): under a switched frame
        /// (acting = owner `alice`, billed = real caller `bob`) the egress ledger
        /// debit lands on `bob`, never on the owner.
        fn egress_debit_lands_on_the_billed_caller_not_the_acting_owner() {
            let listener = Listener::start(ok_reply(OK_BODY));
            let exec = executor_with(listener.port(), &[]);
            complete(exec.ctx(), &alice(), &bob(), TEST_VERB, req(one_message())).expect("completes");
            assert_eq!(listener.requests().len(), 1, "the call reached the provider");
            let q = exec.ctx().quotas();
            assert_eq!(q.egress_usage("bob").0, 1, "the billed caller was debited");
            assert_eq!(q.egress_usage("alice"), (0, 0, 0), "the acting owner's ledger is untouched");
        }
        /// A caller already at their own egress cap is refused (`quota`) before
        /// dispatch even though the acting owner is far under it.
        fn egress_cap_gate_refuses_a_caller_over_cap_while_the_owner_is_under() {
            let listener = Listener::start(ok_reply(OK_BODY));
            let exec = executor_with_egress_cap(listener.port(), 1);
            exec.ctx().quotas().debit_egress("bob", 1, 1);
            let err = complete(exec.ctx(), &alice(), &bob(), TEST_VERB, req(one_message()))
                .expect_err("bob is over his own egress cap");
            assert_eq!(err.code, egress::QUOTA);
            assert!(err.detail.contains("rule quota"), "got {}", err.detail);
            assert!(listener.requests().is_empty(), "the refusal never reached the provider");
        }
        /// An owner over the egress cap must NOT block a caller who is under it
        /// (the owner's ledger is not the caller's).
        fn egress_cap_gate_ignores_an_owner_over_cap_when_the_caller_is_under() {
            let listener = Listener::start(ok_reply(OK_BODY));
            let exec = executor_with_egress_cap(listener.port(), 1);
            exec.ctx().quotas().debit_egress("alice", 1, 1);
            complete(exec.ctx(), &alice(), &bob(), TEST_VERB, req(one_message()))
                .expect("bob is under his own cap; alice's usage is irrelevant");
            assert_eq!(listener.requests().len(), 1);
            assert_eq!(exec.ctx().quotas().egress_usage("bob").0, 1);
        }
        crate::tests::test_support::run_cases!(
            d6_5_billed_principal_is_the_real_caller_not_the_acting_one,
            egress_debit_lands_on_the_billed_caller_not_the_acting_owner,
            egress_cap_gate_refuses_a_caller_over_cap_while_the_owner_is_under,
            egress_cap_gate_ignores_an_owner_over_cap_when_the_caller_is_under,
        );
    }

    #[test]
    fn egress_quota_unswitched_frame_cases() {
        /// Guard: an unswitched frame (acting == billed) still gates and debits
        /// that one principal.
        fn egress_quota_unswitched_frame_gates_and_debits_the_one_principal() {
            let listener = Listener::start(ok_reply(OK_BODY));
            let exec = executor_with_egress_cap(listener.port(), 1);
            complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect("first call");
            assert_eq!(exec.ctx().quotas().egress_usage("alice").0, 1, "debited");
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message()))
                .expect_err("alice is now at her cap");
            assert_eq!(err.code, egress::QUOTA);
            assert_eq!(listener.requests().len(), 1, "the second call never reached the provider");
        }
        /// The tier ladder's Tier-0 rung: `Usage.meter_tier == 0` and
        /// `estimated_usd_micros` stays `None` — never a usd figure — and the
        /// ledger row reconciles at zero.
        fn d6_tier0_never_reports_a_usd_figure() {
            let listener = Listener::start(ok_reply(
                r#"{"content":[{"type":"text","text":"hi"}],"model":"claude-3-5-sonnet","stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#,
            ));
            let exec = executor_with(listener.port(), &[]);
            let resp = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())).expect("completes");
            assert_eq!(resp.usage.meter_tier, 0);
            assert!(resp.usage.estimated_usd_micros.is_none());
            let row = budget_row(&exec, 1);
            assert_eq!(row.str_of("usdMicros"), Some("0"));
        }
        /// Tier 1: the response reports the connector's own conservative
        /// estimate, and the ledger row reconciles at exactly that figure.
        fn d6_tier1_reports_and_bills_the_estimate() {
            let listener = Listener::start(ok_reply(
                r#"{"content":[{"type":"text","text":"hi"}],"model":"claude-3-5-sonnet","stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#,
            ));
            let exec = executor_with(listener.port(), &[("meterTier", "1"), ("estimateUsdMicrosPerCall", "777")]);
            let (result, line) =
                capture_audit_line(|| complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())));
            let resp = result.expect("completes");
            assert!(line.contains(" kind=llm meter_tier=1 input_tokens=1 output_tokens=1 cache_read_tokens=0 usd_micros=777 estimate=true ts="), "{line}");
            assert_eq!(resp.usage.meter_tier, 1);
            assert_eq!(resp.usage.estimated_usd_micros, Some(777));
            let row = budget_row(&exec, 1);
            assert_eq!(row.str_of("usdMicros"), Some("777"));
            assert_eq!(row.str_of("estimate"), Some("true"));
        }
        /// Tier 2 with a real usage block: the response reports the RECONCILED
        /// figure — `pricing` applied to the provider's own reported tokens
        /// (`budget::tier2_usd_micros`, the SAME arithmetic `budget::tests`
        /// pins) — never the pre-send estimate, and the row is marked `warm`
        /// (cache-read tokens present) with `estimate:"false"`.
        fn d6_tier2_reconciles_real_usage_over_the_estimate() {
            let listener = Listener::start(ok_reply(
                r#"{"content":[{"type":"text","text":"hi"}],"model":"claude-3-5-sonnet","stop_reason":"end_turn",
                    "usage":{"input_tokens":100,"output_tokens":40,"cache_read_input_tokens":10}}"#,
            ));
            let exec = executor_with(
                listener.port(),
                &[
                    ("meterTier", "2"),
                    ("estimateUsdMicrosPerCall", "1000"),
                    (
                        "pricing",
                        r#"{"inputPerMTok":"3000000","outputPerMTok":"15000000","cacheReadPerMTok":"1000000"}"#,
                    ),
                ],
            );
            let (result, line) =
                capture_audit_line(|| complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())));
            let resp = result.expect("completes");
            assert!(line.contains(" meter_tier=2 input_tokens=100 output_tokens=40 cache_read_tokens=10 usd_micros=910 estimate=false ts="), "{line}");
            let expected = budget::tier2_usd_micros(100, 40, 10, 3_000_000, 15_000_000, 1_000_000);
            assert_eq!(resp.usage.meter_tier, 2);
            assert_eq!(resp.usage.estimated_usd_micros, Some(expected as u64));
            assert_ne!(expected, 1000, "the reconciled figure must differ from the pre-send estimate");
            let row = budget_row(&exec, 1);
            assert_eq!(row.str_of("usdMicros"), Some(expected.to_string().as_str()));
            assert_eq!(row.str_of("estimate"), Some("false"));
            assert_eq!(row.str_of("cacheState"), Some("warm"));
            assert_eq!(row.str_of("inputTokens"), Some("100"));
        }
        crate::tests::test_support::run_cases!(
            egress_quota_unswitched_frame_gates_and_debits_the_one_principal,
            d6_tier0_never_reports_a_usd_figure,
            d6_tier1_reports_and_bills_the_estimate,
            d6_tier2_reconciles_real_usage_over_the_estimate,
        );
    }

    // ---- the budget keys a caller by the budget owner's pairwise id ----

    const MARKER: &str = "zzmark1549";

    fn marker() -> Principal {
        Principal { subject: Some(MARKER.into()), ..Default::default() }
    }

    /// The budget's state and its ledger rows `1..=rows`, every stored value in one string.
    fn budget_dump(exec: &WasmtimeExecutor, rows: u128) -> String {
        let mut out = format!("{:?}", exec.object_get(&format!("{BUDGET}/state"), &alice()).expect("state readable"));
        for seq in 1..=rows {
            out.push_str(&format!("{:?}", budget_row(exec, seq)));
        }
        out
    }

    fn by_subject_keys(totals: &Value) -> Vec<String> {
        totals.get("bySubject").and_then(Value::as_object).map_or_else(Vec::new, |m| m.keys().cloned().collect())
    }

    #[test]
    fn d6_tier2_no_usage_cases() {
        /// Tier 2 with NO usage block in the response: reconciles at the
        /// (conservative) estimate, `estimate` stays `"true"` — the
        /// `Tier2NoUsage` path, distinct from a genuinely-zero-token response.
        fn d6_tier2_no_usage_block_bills_the_estimate() {
            let listener = Listener::start(ok_reply(
                r#"{"content":[{"type":"text","text":"hi"}],"model":"claude-3-5-sonnet","stop_reason":"end_turn"}"#,
            ));
            let exec = executor_with(
                listener.port(),
                &[
                    ("meterTier", "2"),
                    ("estimateUsdMicrosPerCall", "555"),
                    (
                        "pricing",
                        r#"{"inputPerMTok":"3000000","outputPerMTok":"15000000","cacheReadPerMTok":"1000000"}"#,
                    ),
                ],
            );
            let (result, line) =
                capture_audit_line(|| complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())));
            let resp = result.expect("completes");
            assert!(
                line.contains(
                    " meter_tier=2 input_tokens=- output_tokens=- cache_read_tokens=- usd_micros=555 estimate=true ts="
                ),
                "{line}"
            );
            assert_eq!(resp.usage.meter_tier, 2);
            assert_eq!(resp.usage.estimated_usd_micros, Some(555));
            let row = budget_row(&exec, 1);
            assert_eq!(row.str_of("usdMicros"), Some("555"));
            assert_eq!(row.str_of("estimate"), Some("true"));
        }
        /// A post-send failure (an upstream error status) still reconciles — at
        /// the estimate, conservative, never zero (D6 point 3) — so the
        /// reservation never lingers to be rediscovered only by the fold.
        fn d6_a_post_send_failure_still_reconciles_at_the_estimate() {
            let listener = Listener::start(status_reply(500, "Internal Server Error", "{}"));
            let exec = executor_with(listener.port(), &[("meterTier", "1"), ("estimateUsdMicrosPerCall", "321")]);
            let (result, line) =
                capture_audit_line(|| complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message())));
            let err = result.expect_err("5xx refuses");
            assert!(
                line.contains(
                    " meter_tier=1 input_tokens=- output_tokens=- cache_read_tokens=- usd_micros=321 estimate=true ts="
                ),
                "{line}"
            );
            assert_eq!(err.code, LLM_UPSTREAM_ERROR);
            let row = budget_row(&exec, 1);
            assert_eq!(row.str_of("usdMicros"), Some("321"));
            assert!(row.contains_key("reconciledAt"), "reconciled, not left open for the fold");
            let totals = budget_totals(&exec);
            assert_eq!(
                totals.get("reservedUsdMicros").and_then(Value::as_str),
                Some("0"),
                "reserved was released back to zero by the reconcile"
            );
        }
        /// I2: a host that discloses real identities keys `bySubject` by the raw invoker
        /// `sub`, never a synthesized name.
        /// A downstream embedder's agent principal IS that raw sub —
        /// `agent:<wsid>:<slug>` (ADR-0023 D5; the downstream client's budget charge
        /// requires `invoker == that string`) — so a host-mediated LLM call
        /// already lands under the SAME `bySubject` key a consumer-mediated one
        /// would. Pinned here rather than left as a prose claim only.
        fn d6_5_by_subject_key_is_the_raw_invoker_sub_matching_the_consumers_agent_principal() {
            let listener = Listener::start(ok_reply(
                r#"{"content":[{"type":"text","text":"hi"}],"model":"claude-3-5-sonnet","stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#,
            ));
            // Raw keys are what a host that discloses real identities writes.
            let exec = executor_disclosing(llm_connector(listener.port(), &[]), &[]);
            let agent = Principal { subject: Some("agent:ws1:slug".into()), ..Default::default() };
            complete(exec.ctx(), &alice(), &agent, TEST_VERB, req(one_message())).expect("completes");
            let totals = budget_totals(&exec);
            let by_subject = totals.get("bySubject").and_then(Value::as_object).expect("bySubject");
            assert!(
                by_subject.contains_key("agent:ws1:slug"),
                "the bySubject key must equal the invoker sub verbatim: {by_subject:?}"
            );
        }
        /// A caller who spends is recorded under the id the budget owner's own verb reads from `subject()`, in
        /// all three copies (`bySubject`, the open reservation, the ledger row), and the real subject is in none.
        fn every_copy_of_the_callers_key_is_the_owners_pairwise_id_never_the_subject() {
            let store = Arc::new(MemStore::new());
            let in_flight: Arc<Mutex<Option<String>>> = Arc::default();
            let (probe_store, probe_slot) = (store.clone(), in_flight.clone());
            let listener = Listener::start_observed(
                ok_reply(OK_BODY),
                1,
                Some(Box::new(move || {
                    let attrs = probe_store.get_attrs(&format!("{BUDGET}/state")).expect("state mid-flight");
                    *probe_slot.lock().unwrap_or_else(|e| e.into_inner()) = attrs.str_of("totals").map(str::to_string);
                })),
            );
            let exec = executor_on(store.clone() as Arc<dyn Store>, llm_connector(listener.port(), &[]), &[]);
            let id = exec_pw(&exec, "alice", MARKER);
            assert_ne!(id, MARKER);
            complete(exec.ctx(), &alice(), &marker(), TEST_VERB, req(one_message())).expect("completes");

            // The intercept fired: the stub saw the call with its reservation open.
            let mid = in_flight
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .expect("the stub read the state mid-flight");
            let mid: Value = serde_json::from_str(&mid).expect("totals parses");
            let open = mid.get("openReservations").and_then(Value::as_object).expect("an open reservation mid-flight");
            assert_eq!(open.len(), 1, "{mid}");
            for e in open.values() {
                assert_eq!(e.get("principal").and_then(Value::as_str), Some(id.as_str()), "open reservation: {mid}");
            }
            assert!(!mid.to_string().contains(MARKER), "the subject is not in the state mid-flight: {mid}");

            let totals = budget_totals(&exec);
            assert_eq!(by_subject_keys(&totals), vec![id.clone()], "bySubject after the reconcile");
            assert_eq!(budget_row(&exec, 1).str_of("principal"), Some(id.as_str()), "ledger row");
            let dump = budget_dump(&exec, 1);
            assert!(!dump.contains(MARKER), "the subject appears nowhere in the budget's records: {dump}");
        }
        crate::tests::test_support::run_cases!(
            d6_tier2_no_usage_block_bills_the_estimate,
            d6_a_post_send_failure_still_reconciles_at_the_estimate,
            d6_5_by_subject_key_is_the_raw_invoker_sub_matching_the_consumers_agent_principal,
            every_copy_of_the_callers_key_is_the_owners_pairwise_id_never_the_subject,
        );
    }

    #[test]
    fn a_pre_send_release_cases() {
        /// A failure before the provider is called releases the reservation; neither the released entry nor its
        /// row may name the subject.
        fn a_pre_send_release_leaves_only_the_pairwise_id() {
            let listener = Listener::start(ok_reply(OK_BODY));
            let exec = executor_with(listener.port(), &[("secretRefs", r#"["ws/1/secrets/absent"]"#)]);
            let id = exec_pw(&exec, "alice", MARKER);
            let err = complete(exec.ctx(), &alice(), &marker(), TEST_VERB, req(one_message()))
                .expect_err("the secret is absent");
            assert!(listener.requests().is_empty(), "nothing reached the network: {err}");
            assert_eq!(budget_row(&exec, 1).str_of("principal"), Some(id.as_str()), "the released row");
            assert_eq!(by_subject_keys(&budget_totals(&exec)), vec![id], "the entry a release keeps");
            let dump = budget_dump(&exec, 1);
            assert!(!dump.contains(MARKER), "the subject appears nowhere after a release: {dump}");
        }
        /// One caller, two budgets with different owners: two different keys, each the one that owner's own verb
        /// reads from `identity.subject()` (`pairwise` over the owner, as `visible_subject` computes it).
        fn two_budgets_with_different_owners_key_one_caller_differently() {
            let store_a: Arc<dyn Store> = Arc::new(MemStore::new());
            let key = identity_key(store_a.as_ref());
            let store_c: Arc<dyn Store> = Arc::new(MemStore::new());
            store_c.put_identity_key(&key, false).expect("share the identity key");

            let la = Listener::start(ok_reply(OK_BODY));
            let exec_a = executor_on(store_a, llm_connector(la.port(), &[]), &[]);
            complete(exec_a.ctx(), &alice(), &bob(), TEST_VERB, req(one_message())).expect("alice's budget");

            let lc = Listener::start(ok_reply(OK_BODY));
            let exec_c = executor_on(store_c, llm_connector(lc.port(), &[("$owner", "carol")]), &[("$owner", "carol")]);
            let carol = Principal { subject: Some("carol".into()), ..Default::default() };
            complete(exec_c.ctx(), &carol, &bob(), TEST_VERB, req(one_message())).expect("carol's budget");

            let key_a = budget_row(&exec_a, 1).str_of("principal").map(str::to_string).expect("row a");
            let key_c = exec_c
                .object_get(&format!("{BUDGET}/ledger/1"), &carol)
                .expect("row c")
                .str_of("principal")
                .map(str::to_string)
                .expect("row c principal");
            assert_eq!(key_a, pw(&key, "alice", "bob"));
            assert_eq!(key_c, pw(&key, "carol", "bob"));
            assert_ne!(key_a, key_c, "the owners must not be able to match bob across budgets");
        }
        /// Ids are pairwise, so a ceiling under the real subject names nobody.
        fn a_sub_ceiling_under_the_real_subject_does_not_bind_a_pairwise_host() {
            let listener = Listener::start(ok_reply(OK_BODY));
            let exec = executor_with_budget(
                listener.port(),
                &[("meterTier", "1"), ("estimateUsdMicrosPerCall", "600")],
                &[("subCeilings", r#"{"bob":{"ceilingUsdMicros":"500"}}"#)],
            );
            complete(exec.ctx(), &alice(), &bob(), TEST_VERB, req(one_message()))
                .expect("a ceiling keyed by the raw subject must not bind the pairwise key");
            assert_eq!(listener.requests().len(), 1, "the call reached the stub");
        }
        /// With disclosure on, keys are real subjects: a raw-subject ceiling binds and the rows name the subject.
        fn with_disclosure_on_the_keys_are_the_real_subject() {
            let listener = Listener::start_n(ok_reply(OK_BODY), 2);
            let exec = executor_disclosing(llm_connector(listener.port(), &[]), &[]);
            complete(exec.ctx(), &alice(), &bob(), TEST_VERB, req(one_message())).expect("completes");
            assert_eq!(budget_row(&exec, 1).str_of("principal"), Some("bob"));
            assert_eq!(by_subject_keys(&budget_totals(&exec)), vec!["bob".to_string()]);

            let exec = executor_disclosing(
                llm_connector(listener.port(), &[("meterTier", "1"), ("estimateUsdMicrosPerCall", "600")]),
                &[("subCeilings", r#"{"bob":{"ceilingUsdMicros":"500"}}"#)],
            );
            let err = complete(exec.ctx(), &alice(), &bob(), TEST_VERB, req(one_message()))
                .expect_err("bob's raw-subject ceiling binds under disclosure");
            assert_eq!(err.code, budget::BUDGET_EXHAUSTED);
        }
        crate::tests::test_support::run_cases!(
            a_pre_send_release_leaves_only_the_pairwise_id,
            two_budgets_with_different_owners_key_one_caller_differently,
            a_sub_ceiling_under_the_real_subject_does_not_bind_a_pairwise_host,
            with_disclosure_on_the_keys_are_the_real_subject,
        );
    }

    #[test]
    fn a_caller_cases() {
        /// A caller who is neither the budget's owner nor its connector's (a runs-as-caller call: acting and billed
        /// are both carol) is keyed as alice, the budget's owner, would read her, never as carol reads herself.
        fn a_caller_who_is_not_the_budgets_owner_is_keyed_for_that_owner() {
            let store = Arc::new(MemStore::new());
            let in_flight: Arc<Mutex<Option<String>>> = Arc::default();
            let (probe_store, probe_slot) = (store.clone(), in_flight.clone());
            let listener = Listener::start_observed(
                ok_reply(OK_BODY),
                1,
                Some(Box::new(move || {
                    let attrs = probe_store.get_attrs(&format!("{BUDGET}/state")).expect("state mid-flight");
                    *probe_slot.lock().unwrap_or_else(|e| e.into_inner()) = attrs.str_of("totals").map(str::to_string);
                })),
            );
            let public_read = r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#;
            let exec = executor_on(
                store.clone() as Arc<dyn Store>,
                llm_connector(listener.port(), &[("$policy", public_read)]),
                &[],
            );
            let mut secret = secret_obj();
            secret.insert("$policy".to_string(), serde_json::Value::from(public_read.to_string()));
            store.put_attrs(SECRET, &secret).expect("open the secret to readers");
            let carol = Principal { subject: Some("carol".into()), ..Default::default() };
            let for_owner = exec_pw(&exec, "alice", "carol");
            let for_herself = exec_pw(&exec, "carol", "carol");
            assert_ne!(for_owner, for_herself);

            complete(exec.ctx(), &carol, &carol, TEST_VERB, req(one_message())).expect("carol completes");

            let mid = in_flight
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .expect("the stub read the state mid-flight");
            let mid: Value = serde_json::from_str(&mid).expect("totals parses");
            let open = mid.get("openReservations").and_then(Value::as_object).expect("an open reservation mid-flight");
            assert_eq!(open.len(), 1, "{mid}");
            for e in open.values() {
                assert_eq!(
                    e.get("principal").and_then(Value::as_str),
                    Some(for_owner.as_str()),
                    "open reservation: {mid}"
                );
            }
            assert_eq!(by_subject_keys(&budget_totals(&exec)), vec![for_owner.clone()], "bySubject");
            assert_eq!(budget_row(&exec, 1).str_of("principal"), Some(for_owner.as_str()), "ledger row");
            let dump = format!("{mid}{}", budget_dump(&exec, 1));
            assert!(!dump.contains(&for_herself), "carol's own id is in no record: {dump}");
        }
        /// A host with neither a key nor disclosure has no id to give the budget, so the call fails with `internal`
        /// before it reserves anything.
        fn a_host_with_no_identity_key_refuses_before_it_reserves() {
            let listener = Listener::start(ok_reply(OK_BODY));
            let exec = executor_with_identity(llm_connector(listener.port(), &[]), &[], |i| {
                i.key = None;
                i.disclose_real = false;
            });
            let before = budget_totals(&exec);
            let err =
                complete(exec.ctx(), &alice(), &bob(), TEST_VERB, req(one_message())).expect_err("no key to key by");
            assert_eq!(err.code, "internal");
            assert!(listener.requests().is_empty(), "nothing reached the network");
            assert_eq!(budget_totals(&exec), before, "the budget state is untouched");
            assert!(exec.object_get(&format!("{BUDGET}/ledger/1"), &alice()).is_none(), "no ledger row was written");
        }
        /// An anonymous billed principal (a `runs_as=owner` verb called anonymously) keeps its label as the key.
        fn an_anonymous_billed_principal_keeps_the_anonymous_key() {
            let listener = Listener::start(ok_reply(OK_BODY));
            let exec = executor_with(listener.port(), &[]);
            complete(exec.ctx(), &alice(), &Principal::default(), TEST_VERB, req(one_message())).expect("completes");
            assert_eq!(budget_row(&exec, 1).str_of("principal"), Some("anonymous"));
            assert_eq!(by_subject_keys(&budget_totals(&exec)), vec!["anonymous".to_string()]);
        }
        /// The line names the real billed principal (not its id) next to the acting one, so an operator can still
        /// attribute a row now that the row holds only an id.
        fn the_audit_line_names_the_real_billed_principal_as_invoker() {
            let listener = Listener::start(ok_reply(OK_BODY));
            let exec = executor_with(listener.port(), &[]);
            let (result, line) =
                capture_audit_line(|| complete(exec.ctx(), &alice(), &marker(), TEST_VERB, req(one_message())));
            result.expect("completes");
            assert!(line.contains(&format!(" principal=alice invoker={MARKER} provider=")), "{line}");
            assert!(
                !line.contains(&exec_pw(&exec, "alice", MARKER)),
                "the line carries the real subject, not the id: {line}"
            );
        }
        crate::tests::test_support::run_cases!(
            a_caller_who_is_not_the_budgets_owner_is_keyed_for_that_owner,
            a_host_with_no_identity_key_refuses_before_it_reserves,
            an_anonymous_billed_principal_keeps_the_anonymous_key,
            the_audit_line_names_the_real_billed_principal_as_invoker,
        );
    }

    #[test]
    fn a_forging_invoker_cannot_cases() {
        /// The billed subject is caller-chosen: spaces and line breaks in it cannot open a field or a record.
        fn a_forging_invoker_cannot_add_a_field_or_a_record() {
            let listener = Listener::start_n(ok_reply(OK_BODY), 2);
            let exec = executor_with(listener.port(), &[]);
            let spaced = Principal { subject: Some("bo seq=9 outcome=ok".into()), ..Default::default() };
            let (result, line) =
                capture_audit_line(|| complete(exec.ctx(), &alice(), &spaced, TEST_VERB, req(one_message())));
            result.expect("completes");
            for key in ["invoker=", "principal=", "seq=", "outcome="] {
                assert_eq!(token_count(&line, key), 1, "one {key} token: {line}");
            }
            assert!(
                line.contains(r" invoker=bo\x20seq=9\x20outcome=ok provider="),
                "the invoker appears escaped: {line}"
            );

            let exec = executor_with(listener.port(), &[]);
            let broken = Principal { subject: Some("bo\nllm-audit: connector=forged".into()), ..Default::default() };
            let (result, line) =
                capture_audit_line(|| complete(exec.ctx(), &alice(), &broken, TEST_VERB, req(one_message())));
            result.expect("completes");
            assert!(line.contains(r" invoker=bo\x0allm-audit:\x20connector=forged provider="), "{line:?}");
        }
        /// A failure BEFORE the first byte of the
        /// request leaves the socket (here, D4's secret-read gate: the connector
        /// names a secret reference that was never seeded) must RELEASE the
        /// reservation `dispatch` already opened, never bill it.
        /// `plane_out` must not be set right after `reserve` — before secret
        /// resolution — or `complete`'s post-parse reconcile runs for a call that
        /// never reached the network and bills the full estimate.
        fn i5_a_pre_send_secret_resolution_failure_releases_the_reservation_not_bills_it() {
            let listener = Listener::start(ok_reply(
                r#"{"content":[],"model":"claude-3-5-sonnet","stop_reason":"end_turn","usage":{"input_tokens":0,"output_tokens":0}}"#,
            ));
            let missing_secret = format!("{SECRET}-missing");
            let exec = executor_with(
                listener.port(),
                &[
                    ("meterTier", "1"),
                    ("estimateUsdMicrosPerCall", "500"),
                    ("secretRefs", format!(r#"["{missing_secret}"]"#).as_str()),
                ],
            );
            let err = complete(exec.ctx(), &alice(), &alice(), TEST_VERB, req(one_message()))
                .expect_err("the secret reference is never seeded, so D4's read gate refuses");
            assert_eq!(err.code, egress::SECRET_DENIED);
            assert!(listener.requests().is_empty(), "a pre-send failure must never reach the network");

            let totals = budget_totals(&exec);
            assert_eq!(
                totals.get("spentUsdMicros").and_then(Value::as_str).unwrap_or("0"),
                "0",
                "a pre-send failure must never bill anything"
            );
            assert_eq!(
                totals.get("reservedUsdMicros").and_then(Value::as_str).unwrap_or("0"),
                "0",
                "the reservation must be released back to zero, not left open for the fold"
            );
            // m-2: the release decremented `totals.calls`
            // (no call ever happened) — the row must agree, not still claim the
            // `calls: "1"` its birth wrote.
            assert_eq!(
                totals.get("calls").and_then(Value::as_str).unwrap_or("0"),
                "0",
                "the release decremented calls too — no call ever happened"
            );
            let row = budget_row(&exec, 1);
            assert_eq!(row.str_of("usdMicros"), Some("0"), "the row is released, not billed at the estimate");
            assert_eq!(row.str_of("released"), Some("true"));
            assert_eq!(row.str_of("calls"), Some("0"), "m-2: the row must agree with totals.calls");
            // I-4: a released row's terminal timestamp is
            // `releasedAt`, distinct from a real reconcile's `reconciledAt`.
            assert!(row.contains_key("releasedAt"), "the row is written terminal, not left open for the fold");
            assert!(!row.contains_key("reconciledAt"), "a release is not a reconcile");
        }
        /// `dispatch` must
        /// leave `plane_out` at `None` for a failure strictly BEFORE the first
        /// byte of the request leaves the socket (D4 secret resolution here) —
        /// `complete` only invokes its post-parse `budget::reconcile` when
        /// `plane_out` is `Some`, and `complete` already handles a pre-send
        /// failure via `budget::release` itself; `plane_out` staying `None` is
        /// what keeps `complete` from ALSO invoking `reconcile` for the same
        /// reservation. Pins that directly, at the source
        /// — where `plane_out` gets set — rather than only through row/totals
        /// state that a correct idempotency guard makes unobservable
        /// either way once the row is already terminal.
        fn m1_plane_out_stays_none_on_a_pre_send_secret_resolution_failure() {
            let missing_secret = format!("{SECRET}-missing");
            // A syntactically valid, non-zero port — `parse_destination` refuses
            // port `"0"` outright (`destination-port`), which would fail this
            // call BEFORE `reserve` ever runs and make this test vacuous for
            // its actual target (the D4 secret-resolution failure AFTER
            // `reserve`). Nothing here ever connects — D4 must refuse first.
            let exec = executor_with(
                1,
                &[
                    ("meterTier", "1"),
                    ("estimateUsdMicrosPerCall", "500"),
                    ("secretRefs", format!(r#"["{missing_secret}"]"#).as_str()),
                ],
            );
            let cfg = exec.ctx().egress_config().expect("egress configured").clone();
            let mut out = DispatchOut::default();
            let err = dispatch(
                exec.ctx(),
                &cfg,
                &alice(),
                &alice(),
                &CostAccount::principal("alice"),
                TEST_VERB,
                &req(one_message()),
                None,
                None,
                &mut out,
            )
            .expect_err("the secret reference is never seeded, so D4's read gate refuses");
            // n-8: assert the error CODE, not merely that
            // dispatch failed — the same strengthening `i5_…` already applies,
            // so a future regression that fails EARLIER for an unrelated reason
            // is self-detecting rather than silently passing this test.
            assert_eq!(err.code, egress::SECRET_DENIED);
            assert!(
                out.plane.is_none(),
                "m-1: plane_out must stay None on a pre-send failure — otherwise complete's post-parse \
                 reconcile ALSO runs for a reservation `dispatch` already released"
            );
        }
        crate::tests::test_support::run_cases!(
            a_forging_invoker_cannot_add_a_field_or_a_record,
            i5_a_pre_send_secret_resolution_failure_releases_the_reservation_not_bills_it,
            m1_plane_out_stays_none_on_a_pre_send_secret_resolution_failure,
        );
    }

    // ---- a stored connector member the caller may not read -----------------

    const READ_BY_BOB: &str = r#"{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}"#;

    /// Every member an `llm` call reads, each at a value that lets bob's call through.
    const FULL: &[(&str, &str)] = &[
        ("$policy", READ_BY_BOB),
        ("pathPrefixes", r#"["/base"]"#),
        ("meterTier", "2"),
        ("estimateUsdMicrosPerCall", "500"),
        ("pricing", r#"{"inputPerMTok":"1","outputPerMTok":"1","cacheReadPerMTok":"1"}"#),
        ("limits", r#"{"timeoutMs":"5"}"#),
    ];

    #[allow(clippy::type_complexity)]
    fn call_with_owner_only(
        extra: &[(&str, &str)],
        members: &[&str],
        who: &Principal,
    ) -> (Result<(), LlmError>, usize, bool, Vec<(String, String)>) {
        let listener = Listener::start(ok_reply(r#"{}"#));
        let store: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
        let exec = executor_on(store.clone(), llm_connector(listener.port(), extra), &[]);
        let mut secret = secret_obj();
        secret.insert("$policy".to_string(), serde_json::Value::from(READ_BY_BOB));
        store.put_attrs(SECRET, &secret).expect("bob may use the secret");
        let route = "ws/{ws}/connectors/{c}:edit";
        crate::tests::test_support::declare_members(&exec, route, members, vec![crate::policy::Subject::Owner]);
        let state = || store.get_attrs(&format!("{BUDGET}/state")).expect("budget state");
        let before = state();
        let (r, events) = crate::tests::test_support::logged(|| {
            complete(exec.ctx(), who, who, TEST_VERB, req(one_message())).map(|_| ())
        });
        (r, listener.requests().len(), state() == before, events)
    }

    #[test]
    fn a_stored_connector_member_the_caller_may_not_read_cases() {
        fn each_host_read_member_refuses_the_call_before_a_reservation() {
            let mut details = std::collections::BTreeSet::new();
            for members in [
                &["kind"][..],
                &["provider"],
                &["destination"],
                &["secretRefs"],
                &["splice"],
                &["splice", "secretRefs"],
                &["budget"],
                &["models"],
                &["pathPrefixes"],
                &["meterTier"],
                &["estimateUsdMicrosPerCall"],
                &["pricing"],
            ] {
                let mut extra = FULL.to_vec();
                if members.contains(&"splice") {
                    extra.push(("splice", r#"{"headers":{}}"#));
                }
                let (r, sent, budget_untouched, events) = call_with_owner_only(&extra, members, &bob());
                let e = r.expect_err("a member the host needs is not readable");
                assert_eq!(e.code, egress::EGRESS_CONNECTOR_INVALID, "{members:?}: {e}");
                assert_eq!((sent, budget_untouched), (0, true), "{members:?}: nothing is sent or reserved");
                for m in members {
                    assert!(!e.detail.contains(&format!("`{m}`")), "{members:?}: the answer names it: {e}");
                }
                details.insert(e.detail);
                let named = format!("members={}", members.join(","));
                assert!(events.iter().any(|(_, m)| m.contains(CONN) && m.contains(&named)), "{members:?}: {events:?}");
            }
            assert_eq!(details.len(), 1, "one answer for every member: {details:?}");
        }
        fn a_readable_record_and_an_unread_member_are_as_before() {
            // The `llm` interface does not read `limits`; the owner reads everything.
            for (members, who) in
                [(&["limits", "note"][..], bob()), (&["models", "meterTier", "pathPrefixes"], alice())]
            {
                let (r, sent, _, _) = call_with_owner_only(FULL, members, &who);
                assert_eq!(sent, 1, "{members:?}: the call is sent: {r:?}");
            }
        }
        fn a_member_the_record_does_not_store_keeps_its_default() {
            let all = ["models", "pathPrefixes", "meterTier", "estimateUsdMicrosPerCall", "pricing", "splice"];
            let (r, sent, _, _) =
                call_with_owner_only(&[("$policy", READ_BY_BOB)], &["pathPrefixes", "meterTier"], &bob());
            assert_eq!(sent, 1, "{r:?}");
            // Without `models` the request names no model, which is refused on its own terms.
            let (r, _, _, _) = call_with_owner_only(&[("$policy", READ_BY_BOB), ("models", "")], &all, &bob());
            assert_eq!(r.expect_err("no model").code, LLM_MODEL_NOT_ALLOWED);
        }
        crate::tests::test_support::run_cases!(
            each_host_read_member_refuses_the_call_before_a_reservation,
            a_readable_record_and_an_unread_member_are_as_before,
            a_member_the_record_does_not_store_keeps_its_default,
        );
    }

    // ---- an inherited value or a default the caller may not read -----------

    #[test]
    fn a_connector_value_from_elsewhere_the_caller_may_not_read_cases() {
        use crate::policy::Subject;
        const ABOVE: &str = "ws/1/connectors";
        const OPEN: &str = r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#;
        /// A `models` that refuses the model bob asks for, and one that allows it.
        const LIMIT: &str = r#"{"allowed":["other"]}"#;
        const WIDE: &str = r#"{"allowed":["claude-3-opus"]}"#;

        /// bob's call over a connector that stores `FULL` without `member`, which `above` or `default` supplies.
        /// Returns also how often the ancestor was read.
        #[allow(clippy::type_complexity)]
        fn call(
            member: &str,
            above: Option<(&str, &str)>,
            read: Subject,
            default: Option<&str>,
        ) -> (Result<(), LlmError>, usize, bool, Vec<(String, String)>, usize) {
            let listener = Listener::start(ok_reply(r#"{}"#));
            let store = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
            let mut extra = FULL.to_vec();
            extra.push((member, ""));
            let exec = executor_on(store.clone(), llm_connector(listener.port(), &extra), &[]);
            let put = |path: &str, policy: &str, mut attrs: crate::store::Attrs| {
                attrs.insert("$owner".to_string(), "alice".into());
                attrs.insert("$policy".to_string(), policy.into());
                store.put_attrs(path, &attrs).expect("seed");
            };
            put(SECRET, READ_BY_BOB, secret_obj());
            if let Some((policy, value)) = above {
                put(ABOVE, policy, BTreeMap::from([(member.to_string(), value.into())]));
            }
            let route = "ws/{ws}/connectors/{c}:edit";
            crate::tests::test_support::declare_inherited(&exec, route, &[member], read, default);
            let ask = CompletionRequest { model: Some("claude-3-opus".to_string()), ..req(one_message()) };
            let state = || store.get_attrs(&format!("{BUDGET}/state")).expect("budget state");
            let before = state();
            let from = store.get_attrs_log().len();
            let (r, events) =
                crate::tests::test_support::logged(|| complete(exec.ctx(), &bob(), &bob(), TEST_VERB, ask).map(|_| ()));
            let reads = store.get_attrs_log()[from..].iter().filter(|p| *p == ABOVE).count();
            (r, listener.requests().len(), state() == before, events, reads)
        }

        fn it_refuses_the_call_before_a_reservation() {
            let (stored, ..) = call_with_owner_only(FULL, &["kind"], &bob());
            let answer = stored.expect_err("stored and hidden").detail;
            let inherited = "members=models(inherited:ws/1/connectors)";
            for (what, above, read, default, logged) in [
                ("default", None, Subject::Owner, Some(LIMIT), "members=models(default)"),
                ("closed ancestor", Some((OWNER_ONLY, LIMIT)), Subject::Public, None, inherited),
                ("read list", Some((OPEN, LIMIT)), Subject::Owner, None, inherited),
                ("wider default", Some((OWNER_ONLY, LIMIT)), Subject::Public, Some(WIDE), inherited),
            ] {
                let (r, sent, budget_untouched, events, reads) = call("models", above, read, default);
                let e = r.expect_err(what);
                assert_eq!(
                    (e.code, sent, budget_untouched),
                    (egress::EGRESS_CONNECTOR_INVALID, 0, true),
                    "{what}: {e}"
                );
                assert_eq!(e.detail, answer, "{what}");
                assert!(events.iter().any(|(_, m)| m.contains(CONN) && m.ends_with(logged)), "{what}: {events:?}");
                assert_eq!(reads, 1, "{what}: the ancestor is read once");
            }
        }
        fn a_value_the_caller_may_read_applies_as_before() {
            for (above, default) in
                [(None, Some(LIMIT)), (Some((OPEN, LIMIT)), None), (Some((OPEN, LIMIT)), Some(WIDE))]
            {
                let (r, sent, _, _, reads) = call("models", above, Subject::Public, default);
                let e = r.expect_err("limited");
                assert_eq!((e.code, sent), (LLM_MODEL_NOT_ALLOWED, 0), "{e}");
                assert_eq!(reads, 1, "the ancestor is read once");
            }
            let (r, sent, ..) = call("models", Some((OPEN, WIDE)), Subject::Public, None);
            assert_eq!(sent, 1, "{r:?}");
        }
        fn each_host_read_member_is_covered_and_no_other() {
            for member in HOST_READ_MEMBERS {
                let (r, sent, budget_untouched, ..) = call(member, None, Subject::Owner, Some("x"));
                let e = r.expect_err(member);
                assert_eq!(
                    (e.code, sent, budget_untouched),
                    (egress::EGRESS_CONNECTOR_INVALID, 0, true),
                    "{member}: {e}"
                );
                assert!(e.detail.contains("rule member-readable"), "{member}: {e}");
            }
            let (r, sent, ..) = call("limits", None, Subject::Owner, Some("x"));
            assert_eq!(sent, 1, "the `llm` interface does not read `limits`: {r:?}");
        }
        crate::tests::test_support::run_cases!(
            it_refuses_the_call_before_a_reservation,
            a_value_the_caller_may_read_applies_as_before,
            each_host_read_member_is_covered_and_no_other,
        );
    }
}
