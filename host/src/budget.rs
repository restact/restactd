//! ADR-0095 D6 — the budget spend plane, over the `<b>/state`
//! `totals` envelope.
//!
//! Two writers share one property, `totals`, on `<b>/state`: this module (the
//! host, via [`ExecCtx::write_host_row`]'s `If-Match`) and an embedder's
//! own CAS'd writer (a data-plane `If-Match` `PUT`, or a verb-tier `set-at-if`,
//! [`ExecCtx::object_set_at_if_since`]) — both use the same write
//! core and so serialize on the SAME per-object write lock
//! (ADR-0061). Every function here reads the object fresh, mutates only the
//! sub-members ADR-0095 D6 enumerates, carries every other sub-member (and every
//! other key inside a `bySubject` entry) through verbatim, and retries on
//! `PreconditionFailed` until the caller's wall budget is exhausted
//! (`unavailable`).
//!
//! This module is self-contained: it knows nothing about the `llm` typed
//! interface, connector records, or pricing. `llm.rs` (its seam) calls
//! [`resolve_budget`] once per invocation, [`reserve`] before dispatch,
//! [`reconcile`] after (on every path — success, timeout, upstream error, scrub
//! failure), and [`tier2_usd_micros`] to turn a tier-2 usage block plus the
//! connector's `pricing` into the `usd_micros` a [`ReconcileOutcome::Tier2`]
//! carries.

use crate::store::AttrsExt;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::auth::Principal;
use crate::store::ObjectPolicyRecord;
use crate::wasm_exec::{registrant_principal, ExecCtx, InvokeError, WritePrecondition};

/// D8's error taxonomy for this plane (ADR-0095).
pub(crate) const BUDGET_UNCONFIGURED: &str = "budget-unconfigured";
pub(crate) const BUDGET_UNGOVERNED: &str = "budget-ungoverned";
pub(crate) const BUDGET_EXHAUSTED: &str = "budget-exhausted";

fn unconfigured(detail: impl Into<String>) -> InvokeError {
    InvokeError::Refused { code: BUDGET_UNCONFIGURED.to_string(), detail: detail.into() }
}

fn ungoverned(detail: impl Into<String>) -> InvokeError {
    InvokeError::Refused { code: BUDGET_UNGOVERNED.to_string(), detail: detail.into() }
}

fn exhausted(detail: impl Into<String>) -> InvokeError {
    InvokeError::Refused { code: BUDGET_EXHAUSTED.to_string(), detail: detail.into() }
}

/// A store read fault is `unavailable` (503, retry), never "absent": the row or root may exist.
fn read_fault(e: InvokeError) -> InvokeError {
    match e {
        InvokeError::Unavailable(m) => busy(m),
        other => other,
    }
}

fn busy(detail: impl Into<String>) -> InvokeError {
    InvokeError::Refused { code: "unavailable".to_string(), detail: detail.into() }
}

/// ADR-0094 D1 rule 3's literal check: the list is EXACTLY `["owner"]`.
fn is_owner_only(list: &[String]) -> bool {
    list.len() == 1 && list[0] == "owner"
}

/// A decimal-integer string → `u128`. Rejects empty, non-digit, and anything
/// `u128::from_str` would (overflow, a leading `+`/`-`) — "usable" per D6's
/// resolve-time check, never defaulted. `pub(crate)` so `llm.rs`'s connector
/// validator parses `estimateUsdMicrosPerCall`/`pricing.*` with the
/// SAME "usable decimal-integer string" rule this module's own resolve-time
/// checks use — one parser, not two.
pub(crate) fn parse_dec(s: &str) -> Option<u128> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u128>().ok()
}

/// Read a decimal-integer sub-member of a JSON object (the `totals` envelope, a
/// `bySubject` entry, a `subCeilings` entry, an `openReservations` entry).
fn json_dec(map: &Map<String, Value>, key: &str) -> Option<u128> {
    dec_member(map.get(key)).ok().flatten()
}

/// [`json_dec`], defaulted to zero — for accrual sub-members that may be
/// legitimately absent on first touch (never for `periodStart`/`nextLedgerSeq`,
/// which are validated as present-and-usable at resolve time).
fn json_dec0(map: &Map<String, Value>, key: &str) -> u128 {
    json_dec(map, key).unwrap_or(0)
}

fn set_dec(map: &mut Map<String, Value>, key: &str, v: u128) {
    map.insert(key.to_string(), Value::String(v.to_string()));
}

/// C1: `spentUsdMicros += (actual − banked)`,
/// saturating in BOTH directions (M-1: every accrual member is store-supplied
/// and this host runs no `[profile] overflow-checks` override, so a release
/// build wraps silently on overflow — `saturating_add`/`saturating_sub`
/// throughout this module cost nothing and turn a wrap into a clamp). Used
/// exactly once, on the "this reservation was already folded" branch of
/// [`reconcile`]/[`release`]: `fold_expired` already banked `banked` as
/// spent (r-1, fix round 4 — the fold's row consultation, m-3, can
/// make this a DIFFERENT, smaller number than the reservation's original
/// `estimate`; `banked` is always what actually landed in `spentUsdMicros`,
/// never what was merely held in `reservedUsdMicros`), so only the DELTA
/// between that banked figure and the real usage belongs here.
fn correct_spent_after_fold(map: &mut Map<String, Value>, actual: u128, banked: u128) {
    let current = json_dec0(map, "spentUsdMicros");
    let corrected = if actual >= banked {
        current.saturating_add(actual - banked)
    } else {
        current.saturating_sub(banked - actual)
    };
    set_dec(map, "spentUsdMicros", corrected);
}

/// A JSON member as a decimal-integer string. Absent is `Ok(None)`; present but not a
/// usable decimal-integer string (number, bool, null, object, array, signed/empty text)
/// is `Err(())`; the caller decides (`attr_dec`/`subject_ceiling` refuse
/// `budget-unconfigured`, #882; `json_dec` reads it as absent).
fn dec_member(v: Option<&Value>) -> Result<Option<u128>, ()> {
    v.map(|v| v.as_str().and_then(parse_dec).ok_or(())).transpose()
}

fn bad_dec(path: &str, key: &str) -> InvokeError {
    unconfigured(format!("the budget at {path:?}: `{key}` is not a decimal-integer string"))
}

/// A top-level `<b>/state` property (owner-written configuration, never inside `totals`).
fn attr_dec(attrs: &crate::store::Attrs, path: &str, key: &str) -> Result<Option<u128>, InvokeError> {
    dec_member(attrs.get(key)).map_err(|()| bad_dec(path, key))
}

/// A row past which no further host
/// write on this plane may ever land — either it went through the one real
/// [`reconcile`] (`reconciledAt`) or it was [`release`]d before ever sending
/// (`releasedAt`). A `folded`/`foldedAt` row is deliberately NOT terminal by
/// this test: `fold_expired` only ever banks a reservation's ESTIMATE as a
/// placeholder, and exactly one later `reconcile` still applies to it,
/// overwriting the placeholder with the real usage (ADR-0095 D6 steps 3/4).
fn row_is_terminal(attrs: &crate::store::Attrs) -> bool {
    attrs.contains_key("reconciledAt") || attrs.contains_key("releasedAt")
}

/// r-1: `totals.foldedReservations[seq]` records BOTH
/// figures the fold knew — `estimate` (what was HELD in `reservedUsdMicros`,
/// always the reservation's own original estimate) and `banked` (what the
/// fold actually moved INTO `spentUsdMicros` — the row's own settled figure
/// when the fold consulted an already-terminal row, m-3, else the same
/// estimate as a conservative placeholder) — if that seq was folded and has
/// not yet been claimed by a reconcile/release or pruned. This — never the
/// row — is the source of truth [`reconcile`] and [`release`] correct
/// against for a folded reservation: the row may be absent, or its own
/// write may have failed, but this is the same CAS that moved the
/// reservation out of `openReservations`, so it is authoritative
/// regardless. Both arm-2 corrections need `banked`, never `estimate` —
/// `reservedUsdMicros` was already fully resolved by the fold itself, so
/// the only thing left to correct is `spentUsdMicros`, against the figure
/// that actually landed there.
///
/// s-5: each entry serializes to **62 bytes**
/// (measured, PR6'), so within one fold horizon (`3 ×
/// RESTACT_EGRESS_MAX_WALL_MS`) the size of `foldedReservations` — like
/// `openReservations` before it — is bounded by `ceilingCalls` when the
/// budget sets one (every unclaimed folded entry still holds its
/// `reserve` `+1` in `calls`, so `|foldedReservations| <= ceilingCalls`
/// is a hard bound); when `ceilingCalls` is unset (the only ceiling a
/// `meter_tier == 0` caller answers to) the bound is soft, set instead by
/// the wall budget and the caller's own admission rate over that horizon
/// — no host-side object-size cap refuses the write either way, so an
/// unbounded-`ceilingCalls` budget under sustained abandoned-call traffic
/// pays only in re-serialization cost on every totals CAS, never a
/// refusal.
fn folded_banked(env: &Map<String, Value>, seq_key: &str) -> Option<u128> {
    env.get("foldedReservations")
        .and_then(Value::as_object)
        .and_then(|m| m.get(seq_key))
        .and_then(Value::as_object)
        .and_then(|e| json_dec(e, "banked"))
}

/// `map[key]` as a JSON object, or an empty one when absent/the wrong shape —
/// an OWNED copy, never a mutable borrow into `map`. This host forbids
/// `unwrap`/`expect`/`panic!` on any request path (workspace lint, BP-H1); a
/// "coerce in place and hand back `&mut`" helper would need an unreachable
/// match arm to satisfy the borrow checker once the coercion already ran, so
/// this module reads sub-objects out, mutates the owned copy, and writes it
/// back with [`put_obj`] instead.
fn get_obj(map: &Map<String, Value>, key: &str) -> Map<String, Value> {
    map.get(key).and_then(Value::as_object).cloned().unwrap_or_default()
}

fn put_obj(map: &mut Map<String, Value>, key: &str, value: Map<String, Value>) {
    map.insert(key.to_string(), Value::Object(value));
}

/// One operator-facing line for a budget refusal whose guest-visible detail names no
/// principal; every value is escaped, the principals being caller- or owner-chosen labels.
fn log_budget_refusal(path: &str, what: &str, who: &[(&str, &str)]) {
    use crate::egress::escape_field;
    let fields: String = who.iter().map(|(k, v)| format!(" {k}='{}'", escape_field(v))).collect();
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_GUEST_AUDIT_LLM,
        "llm-budget: refused: {what} budget={}{fields}",
        escape_field(path)
    );
}

/// The members of `<b>/state` a reserve reads.
const STATE_MEMBERS: [&str; 5] = ["totals", "periodSeconds", "ceilingCalls", "ceilingUsdMicros", "subCeilings"];
/// The pre-envelope accrual members, refused at the top level.
const FLAT_MEMBERS: [&str; 4] = ["periodStart", "spentUsdMicros", "calls", "bySubject"];

/// Refuses a budget when a member the host needs has a value its owner may not read, wherever it is: only a member
/// with no value is read as absent. The answer names neither member nor place (it reaches a guest); the log does.
fn refuse_withheld(state_path: &str, withheld: &[crate::wasm_exec::Withheld]) -> Result<(), InvokeError> {
    let needed = STATE_MEMBERS.iter().chain(&FLAT_MEMBERS);
    let Some(members) = crate::wasm_exec::withheld_for_log(withheld, needed) else { return Ok(()) };
    log_budget_refusal(state_path, "the budget's owner may not read members the host needs", &[("members", &members)]);
    Err(unconfigured(format!(
        "the budget at {state_path:?}: a member the host needs has a value its owner may not read"
    )))
}

/// `<b>`'s per-principal sub-ceiling, from the top-level `subCeilings` property:
/// `{"<principal>": {"ceilingUsdMicros": "<n>"}, …}`. `Ok(None)` when the map, the
/// caller's entry, or its `ceilingUsdMicros` is absent (bounded by the root ceiling
/// only); a present-but-malformed map, caller entry or field refuses (#882). Other
/// principals' entries are not inspected.
fn subject_ceiling(attrs: &crate::store::Attrs, path: &str, principal: &str) -> Result<Option<u128>, InvokeError> {
    let Some(raw) = attrs.get("subCeilings") else { return Ok(None) };
    let v: Value = raw
        .as_str()
        .and_then(|s| serde_json::from_str(s).ok())
        .ok_or_else(|| unconfigured(format!("the budget at {path:?}: `subCeilings` is not a JSON-encoded string")))?;
    let map = v
        .as_object()
        .ok_or_else(|| unconfigured(format!("the budget at {path:?}: `subCeilings` is not a JSON object")))?;
    let Some(entry) = map.get(principal) else { return Ok(None) };
    let entry = entry.as_object().ok_or_else(|| {
        // The detail reaches a guest, so the entry's principal is logged, not named there.
        log_budget_refusal(path, "a `subCeilings` entry is not an object", &[("key", principal)]);
        unconfigured(format!("the budget at {path:?}: a `subCeilings` entry is not an object"))
    })?;
    dec_member(entry.get("ceilingUsdMicros")).map_err(|()| bad_dec(path, "subCeilings entry `ceilingUsdMicros`"))
}

/// `totals` as a JSON object, no shape check (what [`resolve_budget`] needs: the shape
/// refusal belongs to the accrual readers, [`parse_totals`]).
fn totals_object(attrs: &crate::store::Attrs) -> Result<Map<String, Value>, InvokeError> {
    let raw = attrs.str_of("totals").ok_or_else(|| unconfigured("`totals` is absent"))?;
    let v: Value = serde_json::from_str(raw).map_err(|_| unconfigured("`totals` is not valid JSON"))?;
    v.as_object().cloned().ok_or_else(|| unconfigured("`totals` is not a JSON object"))
}

/// Parses `totals` and validates its SHAPE once for every accrual reader (#886): absent /
/// non-JSON / non-object refuse; `periodStart`/`nextLedgerSeq` must be usable decimal strings;
/// the other root accrual members and each entry's host-read decimal members may be absent
/// (zero on first touch) but, when present, must be decimal-integer strings;
/// `bySubject`/`openReservations`/`foldedReservations` may be absent but, when present, must be
/// objects of objects (reservation groups keyed by canonical decimal seq; an open entry's
/// `principal` must be a string). Every entry is checked (one corrupt entry is a corrupt
/// envelope). Unknown members are left untouched. Refusal is `budget-unconfigured`; a
/// `bySubject` key (another principal's subject) is never printed.
fn parse_totals(attrs: &crate::store::Attrs, path: &str) -> Result<Map<String, Value>, InvokeError> {
    let env = totals_object(attrs)?;
    let bad =
        |what: &dyn std::fmt::Display| unconfigured(format!("the budget at {path:?}: `totals` is malformed: {what}"));
    let check = |m: &Map<String, Value>, keys: &[&str], at: &dyn Fn() -> String| -> Result<(), InvokeError> {
        for k in keys {
            dec_member(m.get(*k)).map_err(|()| bad(&format_args!("{}`{k}` is not a decimal-integer string", at())))?;
        }
        Ok(())
    };
    for k in ["periodStart", "nextLedgerSeq"] {
        if json_dec(&env, k).is_none() {
            return Err(bad(&format_args!("`{k}` is missing or not a usable decimal-integer string")));
        }
    }
    check(&env, &["calls", "reservedUsdMicros", "spentUsdMicros", "lastPeriodSpentUsdMicros"], &String::new)?;
    for (group, keys) in [
        ("bySubject", &["calls", "reservedUsdMicros", "spentUsdMicros"][..]),
        ("openReservations", &["usdMicros", "reservedAt"][..]),
        ("foldedReservations", &["banked", "foldedAt"][..]),
    ] {
        let Some(g) = env.get(group) else { continue };
        let g = g.as_object().ok_or_else(|| bad(&format_args!("`{group}` is not a JSON object")))?;
        let keyed = group != "bySubject";
        for (name, e) in g {
            let label = || if keyed { format!("`{group}` entry {name:?} ") } else { format!("a `{group}` entry ") };
            if keyed && parse_dec(name).is_none_or(|n| n.to_string() != *name) {
                return Err(bad(&format_args!("`{group}` key {name:?} is not a canonical decimal seq")));
            }
            let e = e.as_object().ok_or_else(|| bad(&format_args!("{}is not a JSON object", label())))?;
            check(e, keys, &label)?;
            if group == "openReservations" && !e.get("principal").is_some_and(Value::is_string) {
                return Err(bad(&format_args!("{}`principal` is not a string", label())));
            }
        }
    }
    Ok(env)
}

/// A `Map<String, Value>` built entirely from this module's own
/// string/object construction (never a float, never a non-UTF8 key) cannot
/// actually fail to serialize — but this host forbids `unwrap`/`expect` on a
/// request path (workspace lint, BP-H1), so a hypothetical failure here is
/// propagated as a refusal rather than silently writing truncated JSON or
/// panicking.
fn serialize_totals(env: &Map<String, Value>) -> Result<String, InvokeError> {
    serde_json::to_string(&Value::Object(env.clone()))
        .map_err(|e| InvokeError::Trap(format!("`totals` failed to serialize: {e}")))
}

/// A resolved, admitted budget root — the output of [`resolve_budget`], and the
/// handle every other function in this module operates against.
#[derive(Clone, Debug)]
pub(crate) struct BudgetRef {
    pub(crate) state_path: String,
    pub(crate) ledger_prefix: String,
    /// `<b>/state`'s own stored `$owner` — every host write on this plane runs
    /// AS this principal (the [ADR-0044] setuid idiom).
    pub(crate) owner: String,
    /// `<b>/state`'s own `$policy.read` matchers (`["owner"]` when it names none), captured at resolve time —
    /// stamped verbatim onto a row's birth `$policy` (the [ADR-0087] birth
    /// idiom: a row inherits the aggregate's read matchers as of when it is
    /// born, not a live re-resolution).
    row_read_matchers: Vec<String>,
}

/// ADR-0095 D2's owner equality and D6's `budget-ungoverned` rule, over D6's
/// envelope: `budget_path` is the connector's own `budget` (`None` ⇒
/// `budget-unconfigured`); `connector_owner` is the connector object's own
/// stored `$owner`. Every refusal here is one of D8's three "no budget to spend
/// against" codes, or `unavailable` on a store fault; `budget-exhausted` is never returned here.
pub(crate) fn resolve_budget(
    exec: &ExecCtx,
    budget_path: Option<&str>,
    connector_owner: &str,
) -> Result<BudgetRef, InvokeError> {
    let root = budget_path
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| unconfigured("the connector carries no `budget`"))?
        .trim_end_matches('/');
    let state_path = format!("{root}/state");
    let ledger_prefix = format!("{root}/ledger");

    // Absent ⇒ `budget-unconfigured` (the host never creates `state`).
    // A store fault is "unavailable" (503), not `budget-unconfigured`: the root may well exist.
    let owner = exec
        .object_owner(&state_path)?
        .ok_or_else(|| unconfigured(format!("no budget root at {state_path:?} (`state` is absent)")))?;

    // ADR-0095 D2: owner-equality on the two records' OWN `$owner` —
    // both carry their own `$policy` (D1 rule 1 for the connector, D6's
    // write-authority rule for `state`, checked below), so this is a plain
    // string comparison, no anchor walk.
    if owner == crate::store::UNMATCHABLE_OWNER {
        return Err(unconfigured(format!("the budget at {state_path:?} carries a non-string `$owner`")));
    }
    if owner != connector_owner {
        // The detail reaches a guest, so the two owners are logged, not named there.
        log_budget_refusal(
            &state_path,
            "the budget is not owned by the connector's owner",
            &[("budget_owner", &owner), ("connector_owner", connector_owner)],
        );
        return Err(unconfigured(format!("the budget at {state_path:?} is not owned by the connector's own owner")));
    }

    // `budget-ungoverned`: `state` MUST carry its OWN `$policy` with `write` and
    // `delete` each literally `["owner"]` (D6's write-authority rule).
    let policy_raw = exec
        .object_own_policy_raw(&state_path)
        .map_err(read_fault)?
        .ok_or_else(|| ungoverned(format!("the budget at {state_path:?} carries no `$policy` of its own")))?;
    let policy: ObjectPolicyRecord = serde_json::from_str(&policy_raw)
        .map_err(|_| ungoverned(format!("the budget at {state_path:?} carries an unparseable `$policy`")))?;
    if !is_owner_only(&policy.write) || !is_owner_only(&policy.delete) {
        return Err(ungoverned(format!(
            "the budget at {state_path:?} must carry `write` and `delete` each exactly [\"owner\"]"
        )));
    }

    // Read `state` AS its own owner (the setuid idiom) to see `totals` and the
    // rest of the top-level configuration.
    let owner_principal = registrant_principal(&owner);
    let (attrs, withheld) = exec
        .read_object_withheld(&state_path, &owner_principal)
        .map_err(read_fault)?
        .ok_or_else(|| unconfigured(format!("the budget at {state_path:?} is unreadable even as its own owner")))?;
    refuse_withheld(&state_path, &withheld)?;

    // ADR-0095 D6: a pre-migration flat spelling is refused, never silently
    // read as though it were the envelope.
    for legacy in FLAT_MEMBERS {
        if attrs.contains_key(legacy) {
            return Err(unconfigured(format!(
                "the budget at {state_path:?} carries a top-level `{legacy}` — the pre-§8 flat \
                 spelling; the accrual belongs inside `totals`"
            )));
        }
    }

    let totals = totals_object(&attrs).map_err(|_| {
        unconfigured(format!("the budget at {state_path:?}'s `totals` is absent, not JSON, or not an object"))
    })?;
    if json_dec(&totals, "periodStart").is_none() {
        return Err(unconfigured(format!(
            "the budget at {state_path:?}'s `totals.periodStart` is missing or not a usable decimal-integer string"
        )));
    }
    if json_dec(&totals, "nextLedgerSeq").is_none() {
        return Err(unconfigured(format!(
            "the budget at {state_path:?}'s `totals.nextLedgerSeq` is missing or not a usable decimal-integer string"
        )));
    }

    // A stored list that is absent or empty admits the owner alone, and the row's birth `$policy` must name `read`.
    let row_read_matchers = if policy.read.is_empty() { vec!["owner".to_string()] } else { policy.read };

    Ok(BudgetRef { state_path, ledger_prefix, owner, row_read_matchers })
}

/// What a reserve bills, before the call is performed.
#[derive(Clone, Debug)]
pub(crate) struct ReserveRequest {
    /// The key the billed principal is filed under: the caller's id as the budget's owner reads it
    /// (ADR-0174), an opaque string here. The billed caller is the real one (D6.5: under `runs_as=owner`
    /// the switched frame's originator, never the switched-to owner).
    pub(crate) principal: String,
    pub(crate) connector: String,
    /// The concrete route (D6's `verb`).
    pub(crate) verb: String,
    pub(crate) meter_tier: u8,
    /// Zero at tier 0 (no usd tracked); `estimateUsdMicrosPerCall` at tier ≥ 1.
    pub(crate) estimate_usd_micros: u128,
}

/// The outcome of an admitted reserve — opaque to the caller beyond what
/// [`reconcile`] needs back.
#[derive(Clone, Debug)]
pub(crate) struct Reservation {
    pub(crate) seq: u128,
    pub(crate) estimate_usd_micros: u128,
    pub(crate) principal: String,
}

/// What actually happened, for [`reconcile`] to bill and stamp the row.
#[derive(Clone, Debug)]
pub(crate) enum ReconcileOutcome {
    /// Tier 0: no usd ever tracked.
    Tier0,
    /// Tier 1: reconciled at the estimate (no real usage available).
    Tier1,
    /// Tier 2 with a real usage block — `usd_micros` is [`tier2_usd_micros`]'s
    /// output over that usage and the connector's `pricing`.
    Tier2 { input_tokens: u64, output_tokens: u64, cache_read_tokens: u64, usd_micros: u128 },
    /// Tier 2 but the response carried no usage block — reconciled at the
    /// estimate, `estimate` stays `"true"`.
    Tier2NoUsage,
    /// A post-send failure (timeout, upstream error, scrub failure) — reconciled
    /// at the estimate, conservative, never zero.
    Failed,
}

/// D5's tier-2 arithmetic, integer-only: `⌈(in×inputPerMTok + out×outputPerMTok +
/// cacheRead×cacheReadPerMTok) / 1_000_000⌉`. `*PerMTok` are usd-micros per
/// million tokens (the connector's `pricing`), any `u128` its owner wrote, so
/// the arithmetic saturates.
pub(crate) fn tier2_usd_micros(
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    input_per_mtok: u128,
    output_per_mtok: u128,
    cache_read_per_mtok: u128,
) -> u128 {
    let cost = |tokens: u64, per_mtok: u128| u128::from(tokens).saturating_mul(per_mtok);
    cost(input_tokens, input_per_mtok)
        .saturating_add(cost(output_tokens, output_per_mtok))
        .saturating_add(cost(cache_read_tokens, cache_read_per_mtok))
        .div_ceil(1_000_000)
}

fn deadline(wall_budget: Duration) -> Instant {
    Instant::now() + wall_budget
}

/// D6 step 1 (reserve), restated: fold expired reservations, roll the period if
/// due, admit or refuse against the two independent ceilings, then apply this
/// reserve's own deltas — all inside one `totals` CAS, retried on `412` until
/// `wall_budget` is exhausted (`unavailable`). On admission, births the ledger
/// row; a row-write refusal releases the reservation (a second, compensating
/// CAS) and refuses `budget-ungoverned`.
pub(crate) fn reserve(
    exec: &ExecCtx,
    budget: &BudgetRef,
    req: ReserveRequest,
    wall_budget: Duration,
    now_ms: u128,
    fold_after_ms: u128,
) -> Result<Reservation, InvokeError> {
    let owner_principal = registrant_principal(&budget.owner);
    let dl = deadline(wall_budget);

    loop {
        if Instant::now() >= dl {
            return Err(busy(format!(
                "reserve on {:?} could not win its compare-and-swap within the call's wall budget",
                budget.state_path
            )));
        }
        let (attrs, etag, withheld) = exec
            .read_object_tagged_withheld(&budget.state_path, &owner_principal)
            .map_err(read_fault)?
            .ok_or_else(|| unconfigured(format!("the budget at {:?} disappeared mid-call", budget.state_path)))?;
        refuse_withheld(&budget.state_path, &withheld)?;
        let mut env = parse_totals(&attrs, &budget.state_path)?;
        // Validate every owner-written ceiling at every tier, before any write (#882).
        let period_seconds = attr_dec(&attrs, &budget.state_path, "periodSeconds")?;
        let ceiling_calls = attr_dec(&attrs, &budget.state_path, "ceilingCalls")?;
        let ceiling_usd = attr_dec(&attrs, &budget.state_path, "ceilingUsdMicros")?;
        let sub_ceiling = subject_ceiling(&attrs, &budget.state_path, &req.principal)?;

        // D6 step 4 (fold), inside this same read-modify-write, before rollover
        // and before this reserve's own deltas.
        let folded = fold_expired(exec, budget, &owner_principal, &mut env, now_ms, fold_after_ms)?;

        // ADR-0095 D6's rollover, grid-aligned.
        apply_rollover_if_due(&budget.state_path, &mut env, now_ms, period_seconds)?;

        // Two independent ceiling comparisons.
        let root_calls = json_dec0(&env, "calls");
        let root_reserved = json_dec0(&env, "reservedUsdMicros");
        let root_spent = json_dec0(&env, "spentUsdMicros");

        if let Some(cc) = ceiling_calls {
            if root_calls.saturating_add(1) > cc {
                return Err(exhausted(format!("root call ceiling ({cc}) reached on {:?}", budget.state_path)));
            }
        }
        if req.meter_tier >= 1 {
            if let Some(cu) = ceiling_usd {
                if root_spent.saturating_add(root_reserved).saturating_add(req.estimate_usd_micros) > cu {
                    return Err(exhausted(format!(
                        "root usd ceiling ({cu}) would be exceeded on {:?}",
                        budget.state_path
                    )));
                }
            }
            if let Some(sc) = sub_ceiling {
                let (s_spent, s_reserved) = env
                    .get("bySubject")
                    .and_then(Value::as_object)
                    .and_then(|m| m.get(req.principal.as_str()))
                    .and_then(Value::as_object)
                    .map(|e| (json_dec0(e, "spentUsdMicros"), json_dec0(e, "reservedUsdMicros")))
                    .unwrap_or((0, 0));
                if s_spent.saturating_add(s_reserved).saturating_add(req.estimate_usd_micros) > sc {
                    // The detail reaches a guest, so the subject is logged, not named there.
                    log_budget_refusal(
                        &budget.state_path,
                        "a sub-ceiling would be exceeded",
                        &[("key", req.principal.as_str())],
                    );
                    return Err(exhausted(format!(
                        "the caller's sub-ceiling ({sc}) would be exceeded on {:?}",
                        budget.state_path
                    )));
                }
            }
        }

        // Admitted: apply this reserve's own deltas.
        set_dec(&mut env, "reservedUsdMicros", root_reserved.saturating_add(req.estimate_usd_micros));
        set_dec(&mut env, "calls", root_calls.saturating_add(1));
        {
            let mut by_subject = get_obj(&env, "bySubject");
            let mut entry = get_obj(&by_subject, &req.principal);
            let sr = json_dec0(&entry, "reservedUsdMicros");
            let sc = json_dec0(&entry, "calls");
            set_dec(&mut entry, "reservedUsdMicros", sr.saturating_add(req.estimate_usd_micros));
            set_dec(&mut entry, "calls", sc.saturating_add(1));
            put_obj(&mut by_subject, &req.principal, entry);
            put_obj(&mut env, "bySubject", by_subject);
        }
        let seq = json_dec(&env, "nextLedgerSeq")
            .ok_or_else(|| unconfigured("`totals.nextLedgerSeq` disappeared mid-call"))?;
        set_dec(&mut env, "nextLedgerSeq", seq.saturating_add(1));
        {
            let mut open = get_obj(&env, "openReservations");
            let mut entry = Map::new();
            entry.insert("principal".to_string(), Value::String(req.principal.clone()));
            entry.insert("usdMicros".to_string(), Value::String(req.estimate_usd_micros.to_string()));
            entry.insert("reservedAt".to_string(), Value::String(now_ms.to_string()));
            open.insert(seq.to_string(), Value::Object(entry));
            put_obj(&mut env, "openReservations", open);
        }

        let mut incoming = BTreeMap::new();
        incoming.insert("totals".to_string(), serde_json::Value::from(serialize_totals(&env)?));
        match exec.write_host_row(
            &budget.state_path,
            &owner_principal,
            incoming,
            Some(WritePrecondition::IfMatch(etag)),
        ) {
            Ok(_) => {
                // CAS won. Best-effort-stamp any folded rows (outside the lock;
                // D6 step 4 tolerates a missing row).
                stamp_folded_rows(exec, budget, &owner_principal, &folded, now_ms);

                match birth_row(exec, budget, &owner_principal, seq, &req, now_ms) {
                    Ok(()) => {
                        return Ok(Reservation {
                            seq,
                            estimate_usd_micros: req.estimate_usd_micros,
                            principal: req.principal,
                        });
                    }
                    Err(row_refused) => {
                        // The code only: a refusal's detail can name a subject or a stored value.
                        let code = crate::http_util::invoke_error_parts(row_refused).1;
                        log_budget_refusal(
                            &budget.state_path,
                            "the ledger row's write was refused",
                            &[("code", &code)],
                        );
                        // The ledger's own governance excludes the owner — the
                        // budget's ledger is part of its governance (D6). Release
                        // the reservation before refusing, so a misgoverned
                        // ledger cannot leak headroom.
                        release_reservation(
                            exec,
                            budget,
                            &owner_principal,
                            seq,
                            &req.principal,
                            req.estimate_usd_micros,
                            wall_budget,
                            now_ms,
                            fold_after_ms,
                        )?;
                        return Err(ungoverned(format!(
                            "the ledger row at {}/{} could not be created — its own governance \
                             excludes the budget's owner",
                            budget.ledger_prefix, seq
                        )));
                    }
                }
            }
            Err(InvokeError::PreconditionFailed(_)) => continue, // retry from the fold
            Err(e) => return Err(e),
        }
    }
}

/// D6 step 3 (reconcile): `reservedUsdMicros -= estimate` (saturating —
/// carried-through error must never go negative), `spentUsdMicros += actual`
/// (per [`ReconcileOutcome`]), the same on `bySubject[principal]`, remove the
/// `openReservations` entry, one `totals` CAS retried on `412` until
/// `wall_budget`; then update the row with the REAL usage — the one and only
/// reconcile, whether or not a fold already banked this reservation's
/// estimate as a placeholder (item 4).
///
/// n-1/n-3: idempotency is decided ENTIRELY from the
/// state THE TOTALS CAS ITSELF COMMITS — never from the row, which may be
/// absent (a crash between the reserve's totals CAS and its row write, or
/// this reconcile's own retry racing a row that was never born) or whose own
/// write may fail. [`reconcile_totals`] (below) is the totals half, in one
/// CAS, with three arms decided from the SAME read: (1) `openReservations`
/// still carries the seq — the normal path; (2) absent, but
/// `foldedReservations` carries it — a fold already banked its own settled
/// figure as spend, so apply only the `actual − banked` correction (r-1,
/// fix round 4) and consume that entry; (3) neither — already
/// reconciled, already released, or the folded entry aged past the prune
/// horizon (a documented, estimate-bounded loss of the row's own
/// completion, never of money; D6) — a no-op on totals. This call then
/// ALWAYS calls [`update_row`], regardless of which arm ran: `update_row`'s
/// own per-row terminal check is what makes "the row is (re)written only if
/// it lacks a terminal stamp" true, so a caller retry after a crash between
/// these two calls still completes the row even though totals already
/// landed (arm 3, that retry).
///
/// r-2: restores round 2's I-2 upfront terminal-row
/// check — deleted in round 3 when idempotency moved onto totals-committed
/// state (n-1/n-3, above) — IN ADDITION to those three arms, not instead of
/// them. A row that already carries `reconciledAt` or `releasedAt` means
/// this call has nothing left to do on EITHER object, checked BEFORE any
/// `totals` read: without this, a reconcile that arrives after
/// [`release`]'s row-first write landed but its OWN totals compensation
/// never ran (the exact m-3 crash) finds `openReservations[seq]` still
/// present (the compensating write never happened) and arm 1 bills `actual`
/// in full against a call the row already says never happened (PR8). This
/// check can ALSO turn a reconcile that would otherwise land in arm 2 (a
/// fold already ran, `foldedReservations[seq]` present) into a pure no-op
/// when a release beat it to the row in between — a STRONGER guarantee than
/// arm 2's own correction (a released call's `spentUsdMicros` is never
/// touched again at all, not merely corrected back to zero), and it is
/// this check, not arm 2, that decides that interleaving.
pub(crate) fn reconcile(
    exec: &ExecCtx,
    budget: &BudgetRef,
    reservation: Reservation,
    outcome: ReconcileOutcome,
    wall_budget: Duration,
    now_ms: u128,
    fold_after_ms: u128,
) -> Result<(), InvokeError> {
    let owner_principal = registrant_principal(&budget.owner);
    let actual = match &outcome {
        ReconcileOutcome::Tier0 => 0,
        ReconcileOutcome::Tier1 => reservation.estimate_usd_micros,
        ReconcileOutcome::Tier2 { usd_micros, .. } => *usd_micros,
        ReconcileOutcome::Tier2NoUsage => reservation.estimate_usd_micros,
        ReconcileOutcome::Failed => reservation.estimate_usd_micros,
    };

    // r-2: the upfront row check, read BEFORE touching totals at all.
    let row_path = format!("{}/{}", budget.ledger_prefix, reservation.seq);
    if let Some(row_attrs) = exec.read_object_checked(&row_path, &owner_principal).map_err(read_fault)? {
        if row_is_terminal(&row_attrs) {
            return Ok(());
        }
    }

    reconcile_totals(exec, budget, &owner_principal, &reservation, actual, wall_budget, now_ms, fold_after_ms)?;

    update_row(exec, budget, &owner_principal, &reservation, &outcome, actual, now_ms, wall_budget)
}

/// [`reconcile`]'s totals half, factored out so the "totals land, THEN the
/// row" ordering is a real code boundary a test
/// can call directly to simulate a crash between the two, not just a
/// comment. Prunes `foldedReservations` first (r-4, fix round 4 —
/// every totals-CAS writer prunes, not just [`reserve`]'s fold pass), then
/// three arms, all decided from ONE read of `totals`:
/// 1. `openReservations[seq]` present — today's normal path: move the
///    estimate out of `reserved`, bank `actual` as spent, remove the entry.
/// 2. Absent, `foldedReservations[seq]` present — apply ONLY the
///    `actual − banked` correction (r-1: the fold already banked `banked`,
///    never `estimate` — see [`folded_banked`]) and remove that entry.
/// 3. Neither — a no-op on totals.
#[allow(clippy::too_many_arguments)]
fn reconcile_totals(
    exec: &ExecCtx,
    budget: &BudgetRef,
    owner_principal: &Principal,
    reservation: &Reservation,
    actual: u128,
    wall_budget: Duration,
    now_ms: u128,
    fold_after_ms: u128,
) -> Result<(), InvokeError> {
    let dl = deadline(wall_budget);
    loop {
        if Instant::now() >= dl {
            return Err(busy("reconcile could not win its compare-and-swap within the call's wall budget"));
        }
        let (attrs, etag) =
            exec.read_object_tagged_checked(&budget.state_path, owner_principal).map_err(read_fault)?.ok_or_else(
                || unconfigured(format!("the budget at {:?} disappeared mid-reconcile", budget.state_path)),
            )?;
        let mut env = parse_totals(&attrs, &budget.state_path)?;
        prune_folded_reservations(&mut env, now_ms, fold_after_ms);

        let seq_key = reservation.seq.to_string();
        let still_open =
            env.get("openReservations").and_then(Value::as_object).map(|o| o.contains_key(&seq_key)).unwrap_or(false);

        if still_open {
            let root_reserved = json_dec0(&env, "reservedUsdMicros").saturating_sub(reservation.estimate_usd_micros);
            let root_spent = json_dec0(&env, "spentUsdMicros").saturating_add(actual);
            set_dec(&mut env, "reservedUsdMicros", root_reserved);
            set_dec(&mut env, "spentUsdMicros", root_spent);
            {
                let mut by_subject = get_obj(&env, "bySubject");
                let mut entry = get_obj(&by_subject, &reservation.principal);
                let sr = json_dec0(&entry, "reservedUsdMicros").saturating_sub(reservation.estimate_usd_micros);
                let ss = json_dec0(&entry, "spentUsdMicros").saturating_add(actual);
                set_dec(&mut entry, "reservedUsdMicros", sr);
                set_dec(&mut entry, "spentUsdMicros", ss);
                put_obj(&mut by_subject, &reservation.principal, entry);
                put_obj(&mut env, "bySubject", by_subject);
            }
            {
                let mut open = get_obj(&env, "openReservations");
                open.remove(&seq_key);
                put_obj(&mut env, "openReservations", open);
            }
        } else if let Some(banked) = folded_banked(&env, &seq_key) {
            correct_spent_after_fold(&mut env, actual, banked);
            {
                let mut by_subject = get_obj(&env, "bySubject");
                let mut entry = get_obj(&by_subject, &reservation.principal);
                correct_spent_after_fold(&mut entry, actual, banked);
                put_obj(&mut by_subject, &reservation.principal, entry);
                put_obj(&mut env, "bySubject", by_subject);
            }
            {
                let mut folded_map = get_obj(&env, "foldedReservations");
                folded_map.remove(&seq_key);
                put_obj(&mut env, "foldedReservations", folded_map);
            }
        } else {
            // Arm 3: already reconciled, already released, or pruned —
            // nothing left to do on totals. No write.
            return Ok(());
        }

        let mut incoming = BTreeMap::new();
        incoming.insert("totals".to_string(), serde_json::Value::from(serialize_totals(&env)?));
        match exec.write_host_row(&budget.state_path, owner_principal, incoming, Some(WritePrecondition::IfMatch(etag)))
        {
            Ok(_) => return Ok(()),
            Err(InvokeError::PreconditionFailed(_)) => continue,
            Err(e) => return Err(e),
        }
    }
}

/// `totals.foldedReservations` entries older than the
/// fold horizon (`fold_after_ms` — the same `3 × RESTACT_EGRESS_MAX_WALL_MS`
/// constant `fold_expired` itself uses) past their own `foldedAt` are
/// removed. Called from inside [`fold_expired`], unconditionally, before
/// that pass's own fold — so a reservation folded IN this same pass is never
/// immediately pruned. A reconcile/release that arrives after this prune has
/// run is arm 3 (neither `openReservations` nor `foldedReservations`): a
/// documented, estimate-bounded loss of the row's own audit completion,
/// never of money (D6 restates this).
fn prune_folded_reservations(env: &mut Map<String, Value>, now_ms: u128, fold_after_ms: u128) {
    let Some(folded) = env.get("foldedReservations").and_then(Value::as_object).cloned() else {
        return;
    };
    let mut kept = Map::new();
    for (seq_str, entry) in folded {
        let folded_at = entry.as_object().and_then(|e| json_dec(e, "foldedAt")).unwrap_or(0);
        if folded_at.saturating_add(fold_after_ms) > now_ms {
            kept.insert(seq_str, entry);
        }
    }
    put_obj(env, "foldedReservations", kept);
}

/// Fold every `openReservations` entry whose `reservedAt + fold_after_ms ≤
/// now_ms`: move its `usdMicros` from reserved to spent on root and subject,
/// remove the entry, and record it in `foldedReservations[seq] :=
/// {estimate, banked, foldedAt}` (`banked` added by
/// r-1/fix round 4) so a LATER reconcile/release can still apply the right
/// correction even with no row to consult. Returns the folded `(seq,
/// principal, usdMicros)` triples so the caller can best-effort-stamp their
/// rows once the totals CAS has landed.
///
/// m-3: normally an expiring entry's own conservative
/// ESTIMATE is the figure to bank — but if its row is ALREADY terminal
/// ([`row_is_terminal`]), the row already carries the true, settled figure
/// (typically `0` for a [`release`] whose totals-compensation write then
/// failed/exhausted its wall budget before it could remove this very entry,
/// leaving it to age into this fold), and that must win over the estimate:
/// banking the estimate on top of an already-known figure would double-count
/// a call this ledger already closed. `reservedUsdMicros` always shrinks by
/// the entry's ORIGINAL held estimate (what `reserve` incremented it by,
/// unconditionally) — never by the settled figure, which can now be a
/// different, smaller number (e.g. a released row settles at `0` while `500`
/// was held); only `spentUsdMicros`/the row stamp use the settled figure.
/// r-1: `foldedReservations[seq]` records BOTH figures
/// — `estimate` (the ORIGINAL held figure, what `reserve` set aside) AND
/// `banked` (what THIS call actually added to `spentUsdMicros` — `usd`,
/// which m-3 can make a DIFFERENT, smaller number than `estimate`). A later
/// [`reconcile`]/[`release`] arm-2 correction reads `banked`, never
/// `estimate` — `reservedUsdMicros` was already fully resolved by this
/// fold, so the only thing left to correct is `spentUsdMicros`, against
/// what actually landed there. Recording `estimate` too (even though no
/// arm-2 correction reads it back) keeps the entry self-describing for any
/// future reader/audit.
fn fold_expired(
    exec: &ExecCtx,
    budget: &BudgetRef,
    owner_principal: &Principal,
    env: &mut Map<String, Value>,
    now_ms: u128,
    fold_after_ms: u128,
) -> Result<Vec<(u128, String, u128)>, InvokeError> {
    prune_folded_reservations(env, now_ms, fold_after_ms);
    let open = env.get("openReservations").and_then(Value::as_object).cloned().unwrap_or_default();
    // Each expired entry carries the ORIGINAL held amount (`held`, always the
    // reservation's own estimate — what `reservedUsdMicros` was incremented by
    // at `reserve` time, so it is always what un-reserves it) separately from
    // the SETTLED amount (`usd` — the row's real terminal figure when the row
    // already carries one, else the same estimate as a conservative
    // placeholder). Before m-3 these were always equal, so one number served
    // both purposes; the row-consultation fix (m-3) can make them diverge
    // (e.g. a released row settles at 0 while the hold was 500), and
    // `reservedUsdMicros` must always shrink by what was actually reserved,
    // never by the settled figure.
    let mut expired: Vec<(String, String, u128, u128)> = Vec::new();
    for (seq_str, entry) in open.iter() {
        let Some(obj) = entry.as_object() else { continue };
        let reserved_at = json_dec0(obj, "reservedAt");
        if reserved_at.saturating_add(fold_after_ms) <= now_ms {
            let principal = obj.get("principal").and_then(Value::as_str).unwrap_or_default().to_string();
            let held = json_dec0(obj, "usdMicros");
            let row_path = format!("{}/{}", budget.ledger_prefix, seq_str);
            let usd = exec
                .read_object_checked(&row_path, owner_principal)
                .map_err(read_fault)?
                .filter(row_is_terminal)
                .and_then(|row| row.str_of("usdMicros").and_then(parse_dec))
                .unwrap_or(held);
            expired.push((seq_str.clone(), principal, held, usd));
        }
    }
    if expired.is_empty() {
        return Ok(Vec::new());
    }

    let mut root_reserved = json_dec0(env, "reservedUsdMicros");
    let mut root_spent = json_dec0(env, "spentUsdMicros");
    let mut by_subject = get_obj(env, "bySubject");
    for (_seq, principal, held, usd) in &expired {
        root_reserved = root_reserved.saturating_sub(*held);
        root_spent = root_spent.saturating_add(*usd);
        let mut entry = get_obj(&by_subject, principal);
        let sr = json_dec0(&entry, "reservedUsdMicros").saturating_sub(*held);
        let ss = json_dec0(&entry, "spentUsdMicros").saturating_add(*usd);
        set_dec(&mut entry, "reservedUsdMicros", sr);
        set_dec(&mut entry, "spentUsdMicros", ss);
        put_obj(&mut by_subject, principal, entry);
    }
    put_obj(env, "bySubject", by_subject);
    set_dec(env, "reservedUsdMicros", root_reserved);
    set_dec(env, "spentUsdMicros", root_spent);
    {
        let mut open_mut = get_obj(env, "openReservations");
        for (seq_str, _, _, _) in &expired {
            open_mut.remove(seq_str);
        }
        put_obj(env, "openReservations", open_mut);
    }
    {
        // Corrected by r-1 (fix round 4): record each
        // newly-folded entry so a later reconcile/release can apply the
        // right correction from totals-committed state alone (n-1/n-3) —
        // `estimate` is always the ORIGINAL held figure (what
        // `reservedUsdMicros` was decremented by, above); `banked` is what
        // was ACTUALLY added to `spentUsdMicros` (`usd`, above — the row's
        // own settled figure when the row was already terminal, else the
        // same estimate). A later arm-2 correction (`correct_spent_after_fold`)
        // must always use `banked`, never `estimate` — subtracting/adding
        // against a figure that was never banked silently erases or invents
        // unrelated spend (r-1).
        let mut folded_map = get_obj(env, "foldedReservations");
        for (seq_str, _principal, held, usd) in &expired {
            let mut entry = Map::new();
            entry.insert("estimate".to_string(), Value::String(held.to_string()));
            entry.insert("banked".to_string(), Value::String(usd.to_string()));
            entry.insert("foldedAt".to_string(), Value::String(now_ms.to_string()));
            folded_map.insert(seq_str.clone(), Value::Object(entry));
        }
        put_obj(env, "foldedReservations", folded_map);
    }

    Ok(expired
        .into_iter()
        .filter_map(|(seq_str, principal, _held, usd)| seq_str.parse::<u128>().ok().map(|seq| (seq, principal, usd)))
        .collect())
}

/// ADR-0095 D6's rollover formula: grid-aligned (the boundary
/// CONTAINING `now_ms`, not `now_ms` itself). `reservedUsdMicros`, every
/// `bySubject[*].reservedUsdMicros`, `nextLedgerSeq`, and `openReservations` are
/// carried untouched. A missing/zero `periodSeconds` never rolls (no configured
/// period); arithmetic overflow refuses `budget-unconfigured` (#887).
fn apply_rollover_if_due(
    path: &str,
    env: &mut Map<String, Value>,
    now_ms: u128,
    period_seconds: Option<u128>,
) -> Result<(), InvokeError> {
    let Some(period_seconds) = period_seconds.filter(|s| *s > 0) else { return Ok(()) };
    let Some(period_start) = json_dec(env, "periodStart") else { return Ok(()) };
    let overflow = || {
        unconfigured(format!(
            "the budget at {path:?}: `periodSeconds`/`totals.periodStart` overflow the rollover arithmetic"
        ))
    };
    let period_ms = period_seconds.checked_mul(1000).ok_or_else(overflow)?;
    if now_ms < period_start.checked_add(period_ms).ok_or_else(overflow)? {
        return Ok(());
    }
    let elapsed = now_ms - period_start;
    let periods = elapsed / period_ms;
    // cannot overflow: periods * period_ms <= elapsed <= now_ms.
    let new_start = period_start + periods * period_ms;

    let spent = json_dec0(env, "spentUsdMicros");
    set_dec(env, "lastPeriodSpentUsdMicros", spent);
    set_dec(env, "spentUsdMicros", 0);
    set_dec(env, "calls", 0);
    set_dec(env, "periodStart", new_start);
    if let Some(by_subject) = env.get_mut("bySubject").and_then(Value::as_object_mut) {
        for entry in by_subject.values_mut() {
            if let Some(obj) = entry.as_object_mut() {
                set_dec(obj, "spentUsdMicros", 0);
                set_dec(obj, "calls", 0);
                // `reservedUsdMicros` carried, untouched.
            }
        }
    }
    Ok(())
}

/// Birth `<b>/ledger/<seq>` (the [ADR-0087] R4/D6 birth idiom): `$owner` =
/// `state`'s owner (first-writer-owns, since the write carries no explicit
/// `$owner`), `$policy = {read: state's read matchers at resolve time,
/// write: ["owner"], delete: ["owner"]}` self-anchoring the row.
fn birth_row(
    exec: &ExecCtx,
    budget: &BudgetRef,
    owner_principal: &Principal,
    seq: u128,
    req: &ReserveRequest,
    now_ms: u128,
) -> Result<(), InvokeError> {
    let row_path = format!("{}/{}", budget.ledger_prefix, seq);
    let policy = ObjectPolicyRecord {
        read: budget.row_read_matchers.clone(),
        write: vec!["owner".to_string()],
        delete: vec!["owner".to_string()],
        inherit: crate::store::Inherit::Off,
        publish: None,
        list: None,
        create: None,
    };
    let policy_json = serde_json::to_string(&policy)
        .map_err(|e| InvokeError::Trap(format!("the row's birth `$policy` failed to serialize: {e}")))?;
    let mut incoming = BTreeMap::new();
    incoming.insert("$policy".to_string(), serde_json::Value::from(policy_json));
    incoming.insert("kind".to_string(), serde_json::Value::from("verb-llm".to_string()));
    incoming.insert("principal".to_string(), serde_json::Value::from(req.principal.clone()));
    incoming.insert("connector".to_string(), serde_json::Value::from(req.connector.clone()));
    incoming.insert("verb".to_string(), serde_json::Value::from(req.verb.clone()));
    incoming.insert("calls".to_string(), serde_json::Value::from("1".to_string()));
    incoming.insert("usdMicros".to_string(), serde_json::Value::from(req.estimate_usd_micros.to_string()));
    incoming.insert("meterTier".to_string(), serde_json::Value::from(req.meter_tier.to_string()));
    incoming.insert("estimate".to_string(), serde_json::Value::from("true".to_string()));
    incoming.insert("cacheState".to_string(), serde_json::Value::from("unknown".to_string()));
    incoming.insert("reservedAt".to_string(), serde_json::Value::from(now_ms.to_string()));
    exec.write_host_row(&row_path, owner_principal, incoming, None).map(|_| ())
}

/// The compensating write when a reservation must be undone before it ever
/// bills anything: the exact inverse of the deltas [`reserve`] applied (root
/// and subject `reservedUsdMicros`/`calls`), remove the `openReservations`
/// entry. `nextLedgerSeq` is NOT rolled back — the sequence is consumed,
/// never reused.
///
/// The SAME three arms as [`reconcile_totals`], decided from one read of
/// `totals`, never from the row, and pruning `foldedReservations` first
/// (every totals-CAS writer prunes):
/// 1. `openReservations[seq]` present (deleting the `still_open` guard lets a
///    second `release` eat an unrelated live reservation's headroom) — today's
///    release: the exact inverse of [`reserve`]'s deltas.
/// 2. Absent, `foldedReservations[seq]` present — the call never happened,
///    but a fold already banked `banked` as a placeholder spend (D6 step
///    4); the correction is `spentUsdMicros -= banked` (r-1: never
///    `estimate` — that placeholder spend comes back out exactly, whatever
///    it actually was) — `reservedUsdMicros` is untouched, the fold already
///    resolved it — and `calls -= 1` on root and subject (r-5: a call that
///    never happened is never counted, whether the correction runs before OR
///    after a fold — a fold itself never touches `calls`, so it is still
///    holding this reservation's `+1` from [`reserve`] until release takes
///    it back out here) — then consume that entry.
/// 3. Neither — already resolved on totals (a concurrent fold's self-heal,
///    C1's original case, or a prior release/reconcile) — a no-op.
#[allow(clippy::too_many_arguments)]
fn release_reservation(
    exec: &ExecCtx,
    budget: &BudgetRef,
    owner_principal: &Principal,
    seq: u128,
    principal: &str,
    estimate: u128,
    wall_budget: Duration,
    now_ms: u128,
    fold_after_ms: u128,
) -> Result<(), InvokeError> {
    let dl = deadline(wall_budget);
    loop {
        if Instant::now() >= dl {
            return Err(busy(
                "releasing a refused reservation could not win its compare-and-swap within the call's wall budget",
            ));
        }
        let (attrs, etag) = exec
            .read_object_tagged_checked(&budget.state_path, owner_principal)
            .map_err(read_fault)?
            .ok_or_else(|| {
            unconfigured(format!("the budget at {:?} disappeared while releasing a reservation", budget.state_path))
        })?;

        let mut env = parse_totals(&attrs, &budget.state_path)?;
        prune_folded_reservations(&mut env, now_ms, fold_after_ms);
        let seq_key = seq.to_string();
        let still_open =
            env.get("openReservations").and_then(Value::as_object).map(|o| o.contains_key(&seq_key)).unwrap_or(false);

        if still_open {
            let new_reserved = json_dec0(&env, "reservedUsdMicros").saturating_sub(estimate);
            let new_calls = json_dec0(&env, "calls").saturating_sub(1);
            set_dec(&mut env, "reservedUsdMicros", new_reserved);
            set_dec(&mut env, "calls", new_calls);
            {
                let mut by_subject = get_obj(&env, "bySubject");
                let mut entry = get_obj(&by_subject, principal);
                let sr = json_dec0(&entry, "reservedUsdMicros").saturating_sub(estimate);
                let sc = json_dec0(&entry, "calls").saturating_sub(1);
                set_dec(&mut entry, "reservedUsdMicros", sr);
                set_dec(&mut entry, "calls", sc);
                put_obj(&mut by_subject, principal, entry);
                put_obj(&mut env, "bySubject", by_subject);
            }
            {
                let mut open = get_obj(&env, "openReservations");
                open.remove(&seq_key);
                put_obj(&mut env, "openReservations", open);
            }
        } else if let Some(banked) = folded_banked(&env, &seq_key) {
            let root_spent = json_dec0(&env, "spentUsdMicros").saturating_sub(banked);
            let new_calls = json_dec0(&env, "calls").saturating_sub(1);
            set_dec(&mut env, "spentUsdMicros", root_spent);
            set_dec(&mut env, "calls", new_calls);
            {
                let mut by_subject = get_obj(&env, "bySubject");
                let mut entry = get_obj(&by_subject, principal);
                let ss = json_dec0(&entry, "spentUsdMicros").saturating_sub(banked);
                let sc = json_dec0(&entry, "calls").saturating_sub(1);
                set_dec(&mut entry, "spentUsdMicros", ss);
                set_dec(&mut entry, "calls", sc);
                put_obj(&mut by_subject, principal, entry);
                put_obj(&mut env, "bySubject", by_subject);
            }
            {
                let mut folded_map = get_obj(&env, "foldedReservations");
                folded_map.remove(&seq_key);
                put_obj(&mut env, "foldedReservations", folded_map);
            }
        } else {
            return Ok(());
        }

        let mut incoming = BTreeMap::new();
        incoming.insert("totals".to_string(), serde_json::Value::from(serialize_totals(&env)?));
        match exec.write_host_row(&budget.state_path, owner_principal, incoming, Some(WritePrecondition::IfMatch(etag)))
        {
            Ok(_) => return Ok(()),
            Err(InvokeError::PreconditionFailed(_)) => continue,
            Err(e) => return Err(e),
        }
    }
}

/// I5: the compensating path for a PRE-SEND failure —
/// secret resolution, or anything else that can fail strictly after
/// [`reserve`] opens a reservation (and births its row) but strictly before
/// the first byte of the request leaves the socket. Such a call never
/// happened as far as the counterparty is concerned, so it is released, not
/// billed: the row is written terminal FIRST — `usdMicros: "0"`,
/// `calls: "0"`, `released: "true"`, `releasedAt` set (immutable from then
/// on, distinct from a real [`reconcile`]'s `reconciledAt` — [`row_is_terminal`]
/// treats either as terminal) — then [`release_reservation`]'s guarded
/// compensating totals write (a no-op if a concurrent fold already claimed
/// this reservation). `llm::dispatch` calls this; `llm::complete`'s own
/// post-parse reconcile never runs for a call that never reaches
/// [`BudgetPlane`] at all.
///
/// m-3: the row lands FIRST, deliberately — the other
/// order (totals first, row second) leaves a row with NO revisit path at all
/// if the row write then fails: `release_reservation` already removed the
/// `openReservations` entry, so `fold_expired` never looks at this seq
/// again, and the row is stuck non-terminal forever. Row-first means the
/// worst case if `release_reservation` then fails is the entry aging into a
/// LATER fold — which `fold_expired`'s own row check (m-3) now recognizes as
/// already-terminal and banks the row's real (here, zero) figure instead of
/// re-billing the estimate, so this order never double-counts.
pub(crate) fn release(
    exec: &ExecCtx,
    budget: &BudgetRef,
    reservation: &Reservation,
    wall_budget: Duration,
    now_ms: u128,
    fold_after_ms: u128,
) -> Result<(), InvokeError> {
    let owner_principal = registrant_principal(&budget.owner);
    release_row(exec, budget, &owner_principal, reservation.seq, now_ms, wall_budget)?;
    release_reservation(
        exec,
        budget,
        &owner_principal,
        reservation.seq,
        &reservation.principal,
        reservation.estimate_usd_micros,
        wall_budget,
        now_ms,
        fold_after_ms,
    )
}

/// The row half of [`release`]: mark `<b>/ledger/<seq>` terminal without
/// billing it. Idempotent and tolerant exactly like [`update_row`] — a
/// missing row (the birth itself never landed) or an already-terminal one
/// (a concurrent fold or reconcile beat this release to it) is a no-op,
/// never an error. m-2: `calls: "0"` alongside
/// `usdMicros: "0"` — [`release_reservation`] decrements `totals.calls` for
/// this reservation (no call ever happened), so the row must agree, not
/// still claim the `calls: "1"` its birth wrote.
fn release_row(
    exec: &ExecCtx,
    budget: &BudgetRef,
    owner_principal: &Principal,
    seq: u128,
    now_ms: u128,
    wall_budget: Duration,
) -> Result<(), InvokeError> {
    let row_path = format!("{}/{}", budget.ledger_prefix, seq);
    let dl = deadline(wall_budget);
    loop {
        if Instant::now() >= dl {
            return Err(busy(
                "releasing a pre-send-failed reservation's row could not win its compare-and-swap within the call's wall budget",
            ));
        }
        let Some((attrs, etag)) = exec.read_object_tagged_checked(&row_path, owner_principal).map_err(read_fault)?
        else {
            return Ok(());
        };
        if row_is_terminal(&attrs) {
            return Ok(());
        }
        let mut incoming = BTreeMap::new();
        incoming.insert("usdMicros".to_string(), serde_json::Value::from("0".to_string()));
        incoming.insert("calls".to_string(), serde_json::Value::from("0".to_string()));
        incoming.insert("estimate".to_string(), serde_json::Value::from("true".to_string()));
        incoming.insert("cacheState".to_string(), serde_json::Value::from("unknown".to_string()));
        incoming.insert("released".to_string(), serde_json::Value::from("true".to_string()));
        incoming.insert("releasedAt".to_string(), serde_json::Value::from(now_ms.to_string()));
        match exec.write_host_row(&row_path, owner_principal, incoming, Some(WritePrecondition::IfMatch(etag))) {
            Ok(_) => return Ok(()),
            Err(InvokeError::PreconditionFailed(_)) => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Best-effort: stamp each folded entry's row `folded`/`foldedAt`/`estimate`
/// if the row exists and is not yet terminal; a missing row, or a lost race
/// against a genuine concurrent reconcile or release (`412`), is tolerated —
/// the totals side has already landed either way (D6 step 4).
///
/// I-1: this NEVER sets `reconciledAt` — a folded row
/// is a placeholder, not final. Exactly one later [`reconcile`] still applies
/// to it (item 3), overwriting `usdMicros`/`estimate`/token counts with the
/// real usage and setting `reconciledAt` for the first time. Before this fix
/// the fold itself set `reconciledAt`, which made [`update_row`]'s own
/// idempotency guard treat the row as already-settled and silently refuse to
/// ever write the real figures.
fn stamp_folded_rows(
    exec: &ExecCtx,
    budget: &BudgetRef,
    owner_principal: &Principal,
    folded: &[(u128, String, u128)],
    now_ms: u128,
) {
    for (seq, _principal, usd) in folded {
        let row_path = format!("{}/{}", budget.ledger_prefix, seq);
        // Best-effort stamp: an unreadable row is skipped and stays non-terminal, so the later
        // reconcile or release still writes its real figure.
        let Ok(Some((attrs, etag))) = exec.read_object_tagged_checked(&row_path, owner_principal) else { continue };
        if row_is_terminal(&attrs) {
            continue;
        }
        let mut incoming = BTreeMap::new();
        incoming.insert("usdMicros".to_string(), serde_json::Value::from(usd.to_string()));
        incoming.insert("estimate".to_string(), serde_json::Value::from("true".to_string()));
        incoming.insert("folded".to_string(), serde_json::Value::from("true".to_string()));
        incoming.insert("foldedAt".to_string(), serde_json::Value::from(now_ms.to_string()));
        let _ = exec.write_host_row(&row_path, owner_principal, incoming, Some(WritePrecondition::IfMatch(etag)));
    }
}

/// Update the row after reconcile — idempotent: a row that is already
/// terminal ([`row_is_terminal`] — `reconciledAt` from an earlier reconcile,
/// or `releasedAt` from a racing [`release`]) is left byte-identical (a retry
/// never rewrites it). A missing row (a crash between the reserve's totals
/// CAS and its row write) is tolerated — the totals side has already landed.
/// A row the fold already stamped `folded`/`foldedAt` (but NOT `reconciledAt`
/// — I-1) is NOT terminal by this test, so this is exactly the write that
/// turns a folded placeholder into the row's one real reconcile.
#[allow(clippy::too_many_arguments)]
fn update_row(
    exec: &ExecCtx,
    budget: &BudgetRef,
    owner_principal: &Principal,
    reservation: &Reservation,
    outcome: &ReconcileOutcome,
    actual: u128,
    now_ms: u128,
    wall_budget: Duration,
) -> Result<(), InvokeError> {
    let row_path = format!("{}/{}", budget.ledger_prefix, reservation.seq);
    let dl = deadline(wall_budget);
    loop {
        if Instant::now() >= dl {
            return Err(busy("the ledger row update could not win its compare-and-swap within the call's wall budget"));
        }
        let Some((attrs, etag)) = exec.read_object_tagged_checked(&row_path, owner_principal).map_err(read_fault)?
        else {
            return Ok(());
        };
        if row_is_terminal(&attrs) {
            return Ok(());
        }
        let mut incoming = BTreeMap::new();
        incoming.insert("usdMicros".to_string(), serde_json::Value::from(actual.to_string()));
        let (estimate_flag, cache_state) = match outcome {
            ReconcileOutcome::Tier2 { input_tokens, output_tokens, cache_read_tokens, .. } => {
                incoming.insert("inputTokens".to_string(), serde_json::Value::from(input_tokens.to_string()));
                incoming.insert("outputTokens".to_string(), serde_json::Value::from(output_tokens.to_string()));
                incoming.insert("cacheReadTokens".to_string(), serde_json::Value::from(cache_read_tokens.to_string()));
                ("false", if *cache_read_tokens > 0 { "warm" } else { "cold" })
            }
            _ => ("true", "unknown"),
        };
        incoming.insert("estimate".to_string(), serde_json::Value::from(estimate_flag.to_string()));
        incoming.insert("cacheState".to_string(), serde_json::Value::from(cache_state.to_string()));
        incoming.insert("reconciledAt".to_string(), serde_json::Value::from(now_ms.to_string()));
        match exec.write_host_row(&row_path, owner_principal, incoming, Some(WritePrecondition::IfMatch(etag))) {
            Ok(_) => return Ok(()),
            Err(InvokeError::PreconditionFailed(_)) => continue,
            Err(e) => return Err(e),
        }
    }
}

/// The real wall clock, epoch milliseconds — for production callers. Tests pass
/// an explicit `now_ms` for determinism.
pub(crate) fn system_now_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemStore;
    use crate::wasm_exec::WasmtimeExecutor;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Barrier};

    fn exec() -> WasmtimeExecutor {
        let store: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
        WasmtimeExecutor::new(store).expect("executor")
    }

    fn owner_p(sub: &str) -> Principal {
        registrant_principal(sub)
    }

    /// Seed `<root>/state` with an owner-only-governed `$policy` plus whatever
    /// extra top-level/`totals` attrs the caller supplies (already-string-valued
    /// — the seed writes exactly what a real embedder would).
    fn seed_state(exec: &WasmtimeExecutor, root: &str, owner: &str, extra: crate::store::Attrs) {
        let p = owner_p(owner);
        let policy = json!({"read": ["public"], "write": ["owner"], "delete": ["owner"]});
        let mut attrs = BTreeMap::new();
        attrs.insert("$policy".to_string(), serde_json::Value::from(policy.to_string()));
        attrs.extend(extra);
        exec.object_put(&format!("{root}/state"), &p, attrs, None).expect("seed state");
    }

    fn totals_str(v: &Value) -> String {
        v.to_string()
    }

    fn base_totals(period_start: u128) -> Value {
        json!({"periodStart": period_start.to_string(), "nextLedgerSeq": "1"})
    }

    fn read_totals(exec: &WasmtimeExecutor, root: &str, owner: &str) -> Map<String, Value> {
        let attrs = exec.object_get(&format!("{root}/state"), &owner_p(owner)).expect("state readable");
        parse_totals(&attrs, "t").expect("totals parses")
    }

    fn refused_code(e: &InvokeError) -> &str {
        match e {
            InvokeError::Refused { code, .. } => code.as_str(),
            other => panic!("expected InvokeError::Refused, got {other:?}"),
        }
    }

    // ---- refusal details name no principal -------------------------------
    // `llm.complete` hands a budget refusal's detail to the calling verb verbatim, so a detail that
    // named the caller or an owner would tell the verb whose call it is (restactd#1495).

    fn refused_detail(e: &InvokeError) -> &str {
        match e {
            InvokeError::Refused { detail, .. } => detail.as_str(),
            other => panic!("expected InvokeError::Refused, got {other:?}"),
        }
    }

    const CALLER: &str = "zzcaller1495";
    const BUDGET_OWNER: &str = "zzbudgetowner1495";
    const CONNECTOR_OWNER: &str = "zzconnector1495";

    fn assert_names_no_principal(case: &str, e: &InvokeError, code: &str) {
        assert_eq!(refused_code(e), code, "{case}");
        let d = refused_detail(e);
        for who in [CALLER, BUDGET_OWNER, CONNECTOR_OWNER] {
            assert!(!d.contains(who), "{case}: the detail names '{who}': {d}");
        }
    }

    #[test]
    fn a_sub_ceiling_refusal_cases() {
        fn a_sub_ceiling_refusal_names_no_principal() {
            let e = exec();
            let mut attrs = BTreeMap::new();
            attrs.insert("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))));
            attrs.insert("ceilingUsdMicros".to_string(), serde_json::Value::from("1000000".to_string()));
            attrs.insert(
                "subCeilings".to_string(),
                serde_json::Value::from(json!({ CALLER: {"ceilingUsdMicros": "100"} }).to_string()),
            );
            seed_state(&e, "ws/b", BUDGET_OWNER, attrs);
            let b = resolve_budget(e.ctx(), Some("ws/b"), BUDGET_OWNER).expect("resolves");
            let err =
                reserve(e.ctx(), &b, req(CALLER, 1, 101), WALL, 1_000, FOLD_AFTER).expect_err("over the sub-ceiling");
            assert_names_no_principal("sub-ceiling", &err, BUDGET_EXHAUSTED);
            assert!(
                refused_detail(&err).contains("sub-ceiling"),
                "the refusal is the sub-ceiling one: {}",
                refused_detail(&err)
            );
            assert!(
                refused_detail(&err).contains("ws/b"),
                "the refusal names the budget path: {}",
                refused_detail(&err)
            );
        }
        fn an_owner_mismatch_refusal_names_no_principal() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                BUDGET_OWNER,
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let err = resolve_budget(e.ctx(), Some("ws/b"), CONNECTOR_OWNER).expect_err("owner mismatch");
            assert_names_no_principal("owner mismatch", &err, BUDGET_UNCONFIGURED);
            assert!(
                refused_detail(&err).contains("ws/b"),
                "the refusal names the budget path: {}",
                refused_detail(&err)
            );
        }
        fn a_malformed_caller_sub_ceiling_entry_names_no_principal() {
            let e = exec();
            let mut attrs = BTreeMap::new();
            attrs.insert("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))));
            attrs.insert("subCeilings".to_string(), serde_json::Value::from(json!({ CALLER: "100" }).to_string()));
            seed_state(&e, "ws/b", BUDGET_OWNER, attrs);
            let b = resolve_budget(e.ctx(), Some("ws/b"), BUDGET_OWNER).expect("resolves");
            let err = reserve(e.ctx(), &b, req(CALLER, 1, 10), WALL, 1_000, FOLD_AFTER)
                .expect_err("a caller entry that is not an object");
            assert_names_no_principal("malformed entry", &err, BUDGET_UNCONFIGURED);
            let d = refused_detail(&err);
            assert!(
                d.contains("subCeilings") && d.contains("ws/b"),
                "the refusal names the field and the budget path: {d}"
            );
        }
        fn resolve_budget_refuses_no_budget_configured() {
            let e = exec();
            let err = resolve_budget(e.ctx(), None, "alice").expect_err("no budget path");
            assert_eq!(refused_code(&err), BUDGET_UNCONFIGURED);
        }
        crate::tests::test_support::run_cases!(
            a_sub_ceiling_refusal_names_no_principal,
            an_owner_mismatch_refusal_names_no_principal,
            a_malformed_caller_sub_ceiling_entry_names_no_principal,
            resolve_budget_refuses_no_budget_configured,
        );
    }

    #[test]
    fn resolve_budget_cases() {
        fn resolve_budget_refuses_absent_state() {
            let e = exec();
            let err = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect_err("absent state");
            assert_eq!(refused_code(&err), BUDGET_UNCONFIGURED);
        }
        fn resolve_budget_refuses_owner_mismatch_b1() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let err = resolve_budget(e.ctx(), Some("ws/b"), "bob").expect_err("owner mismatch");
            assert_eq!(refused_code(&err), BUDGET_UNCONFIGURED);
        }
        fn resolve_budget_admits_owner_equality_regardless_of_anchor_shape() {
            let mut e = exec();
            e.set_policy_inheritance(true);
            // Layout 1: the budget root is itself a marked (`inherit:true`) anchor.
            let p = owner_p("alice");
            let anchor_policy = json!({"read": ["public"], "write": ["owner"], "delete": ["owner"], "inherit": true});
            let mut attrs = BTreeMap::new();
            attrs.insert("$policy".to_string(), serde_json::Value::from(anchor_policy.to_string()));
            attrs.insert("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))));
            e.object_put("ws1/budget/state", &p, attrs, None).expect("seed marked-anchor state");
            assert!(resolve_budget(e.ctx(), Some("ws1/budget"), "alice").is_ok());

            // Layout 2: an unmarked state under an (unrelated) workspace anchor, same
            // owner. Ownership equality is position-independent.
            seed_state(
                &e,
                "ws2/nested/budget",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            assert!(resolve_budget(e.ctx(), Some("ws2/nested/budget"), "alice").is_ok());
        }
        fn resolve_budget_refuses_ungoverned_write_list() {
            let e = exec();
            let p = owner_p("alice");
            let bad = json!({"read": ["public"], "write": ["owner", "sub:alice"], "delete": ["owner"]});
            let mut attrs = BTreeMap::new();
            attrs.insert("$policy".to_string(), serde_json::Value::from(bad.to_string()));
            attrs.insert("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))));
            e.object_put("ws/b/state", &p, attrs, None).expect("seed");
            let err = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect_err("write list not literal owner");
            assert_eq!(refused_code(&err), BUDGET_UNGOVERNED);
        }
        crate::tests::test_support::run_cases!(
            resolve_budget_refuses_absent_state,
            resolve_budget_refuses_owner_mismatch_b1,
            resolve_budget_admits_owner_equality_regardless_of_anchor_shape,
            resolve_budget_refuses_ungoverned_write_list,
        );
    }

    // ---- reserve / reconcile: the tier ladder -----------------------------

    fn req(principal: &str, tier: u8, estimate: u128) -> ReserveRequest {
        ReserveRequest {
            principal: principal.to_string(),
            connector: "connectors/c1".to_string(),
            verb: "ws/1:doThing".to_string(),
            meter_tier: tier,
            estimate_usd_micros: estimate,
        }
    }

    const WALL: Duration = Duration::from_millis(500);
    const FOLD_AFTER: u128 = 60_000;

    #[test]
    fn resolve_budget_refuses_ungoverned_cases() {
        fn resolve_budget_refuses_ungoverned_delete_list() {
            let e = exec();
            let p = owner_p("alice");
            let bad = json!({"read": ["public"], "write": ["owner"], "delete": ["public"]});
            let mut attrs = BTreeMap::new();
            attrs.insert("$policy".to_string(), serde_json::Value::from(bad.to_string()));
            attrs.insert("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))));
            e.object_put("ws/b/state", &p, attrs, None).expect("seed");
            let err = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect_err("delete list not owner-only");
            assert_eq!(refused_code(&err), BUDGET_UNGOVERNED);
        }
        fn resolve_budget_refuses_legacy_top_level_members() {
            for legacy in ["periodStart", "spentUsdMicros", "calls", "bySubject"] {
                let e = exec();
                seed_state(
                    &e,
                    "ws/b",
                    "alice",
                    BTreeMap::from([
                        ("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0)))),
                        (legacy.to_string(), serde_json::Value::from("0".to_string())),
                    ]),
                );
                let err = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect_err(legacy);
                assert_eq!(refused_code(&err), BUDGET_UNCONFIGURED, "legacy member {legacy}");
            }
        }
        fn resolve_budget_refuses_unusable_totals_variants() {
            // Absent `totals`.
            let e = exec();
            seed_state(&e, "ws/b", "alice", BTreeMap::new());
            assert_eq!(refused_code(&resolve_budget(e.ctx(), Some("ws/b"), "alice").unwrap_err()), BUDGET_UNCONFIGURED);

            // Not JSON.
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from("{not json".to_string()))]),
            );
            assert_eq!(refused_code(&resolve_budget(e.ctx(), Some("ws/b"), "alice").unwrap_err()), BUDGET_UNCONFIGURED);

            // Not an object.
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from("[1,2,3]".to_string()))]),
            );
            assert_eq!(refused_code(&resolve_budget(e.ctx(), Some("ws/b"), "alice").unwrap_err()), BUDGET_UNCONFIGURED);

            // Missing `periodStart`.
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([(
                    "totals".to_string(),
                    serde_json::Value::from(json!({"nextLedgerSeq": "1"}).to_string()),
                )]),
            );
            assert_eq!(refused_code(&resolve_budget(e.ctx(), Some("ws/b"), "alice").unwrap_err()), BUDGET_UNCONFIGURED);

            // Missing `nextLedgerSeq`.
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([(
                    "totals".to_string(),
                    serde_json::Value::from(json!({"periodStart": "0"}).to_string()),
                )]),
            );
            assert_eq!(refused_code(&resolve_budget(e.ctx(), Some("ws/b"), "alice").unwrap_err()), BUDGET_UNCONFIGURED);
        }
        /// ADR-0148 D1: a state object that also holds `$blob` keeps a tag covering its members, so
        /// `reserve` commits its CAS (it does not end `busy`) and every call is counted.
        fn reserve_on_a_state_that_holds_a_blob_commits_and_counts_every_call() {
            let e = exec();
            e.object_put_blob("ws/b/state", &owner_p("alice"), "application/octet-stream", vec![1], None)
                .expect("blob");
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r1 = reserve(e.ctx(), &b, req("bob", 0, 0), WALL, 1_000, FOLD_AFTER).expect("first reserve commits");
            let r2 = reserve(e.ctx(), &b, req("bob", 0, 0), WALL, 1_000, FOLD_AFTER).expect("second reserve commits");
            assert_eq!((r1.seq, r2.seq), (1, 2));
            assert_eq!(json_dec0(&read_totals(&e, "ws/b", "alice"), "calls"), 2);
        }
        crate::tests::test_support::run_cases!(
            resolve_budget_refuses_ungoverned_delete_list,
            resolve_budget_refuses_legacy_top_level_members,
            resolve_budget_refuses_unusable_totals_variants,
            reserve_on_a_state_that_holds_a_blob_commits_and_counts_every_call,
        );
    }

    #[test]
    fn reserve_then_reconcile_tier0_cases() {
        fn reserve_then_reconcile_tier0_never_tracks_usd() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r = reserve(e.ctx(), &b, req("bob", 0, 0), WALL, 1_000, FOLD_AFTER).expect("admitted");
            assert_eq!(r.seq, 1);
            let mid = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&mid, "reservedUsdMicros"), 0);
            assert_eq!(json_dec0(&mid, "calls"), 1);

            reconcile(e.ctx(), &b, r, ReconcileOutcome::Tier0, WALL, 1_500, FOLD_AFTER).expect("reconciles");
            let end = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&end, "spentUsdMicros"), 0);
            assert_eq!(json_dec0(&end, "reservedUsdMicros"), 0);

            let row = e.object_get("ws/b/ledger/1", &owner_p("alice")).expect("row exists");
            assert_eq!(row.str_of("kind"), Some("verb-llm"));
            assert_eq!(row.str_of("principal"), Some("bob"));
            assert_eq!(row.str_of("usdMicros"), Some("0"));
            assert_eq!(row.str_of("estimate"), Some("true"));
            assert_eq!(row.str_of("cacheState"), Some("unknown"));
            assert!(row.contains_key("reconciledAt"));
        }
        fn reserve_then_reconcile_tier1_bills_the_estimate() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r = reserve(e.ctx(), &b, req("bob", 1, 500), WALL, 1_000, FOLD_AFTER).expect("admitted");
            reconcile(e.ctx(), &b, r, ReconcileOutcome::Tier1, WALL, 1_500, FOLD_AFTER).expect("reconciles");
            let end = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&end, "spentUsdMicros"), 500);
            assert_eq!(json_dec0(&end, "reservedUsdMicros"), 0);
            let row = e.object_get("ws/b/ledger/1", &owner_p("alice")).expect("row exists");
            assert_eq!(row.str_of("usdMicros"), Some("500"));
            assert_eq!(row.str_of("estimate"), Some("true"));
        }
        fn tier2_arithmetic_matches_the_consumer_fixture() {
            // 100 input @ 3,000,000/Mtok + 40 output @ 15,000,000/Mtok = 900 micros.
            assert_eq!(tier2_usd_micros(100, 40, 0, 3_000_000, 15_000_000, 0), 900);
            // Ceiling division: any remainder rounds UP.
            assert_eq!(tier2_usd_micros(1, 0, 0, 1, 0, 0), 1);
            assert_eq!(tier2_usd_micros(0, 0, 0, 0, 0, 0), 0);
            // A price is any u128 the record's owner wrote: a wrapped product or sum would bill next to nothing.
            let most = u128::MAX.div_ceil(1_000_000);
            assert_eq!(tier2_usd_micros(2, 0, 0, 1 << 127, 0, 0), most);
            assert_eq!(tier2_usd_micros(0, 2, 0, 0, 1 << 127, 0), most);
            assert_eq!(tier2_usd_micros(0, 0, 2, 0, 0, 1 << 127), most);
            assert_eq!(tier2_usd_micros(1, 1, 0, 1 << 127, 1 << 127, 0), most);
            assert_eq!(tier2_usd_micros(0, 1, 1, 0, 1 << 127, 1 << 127), most);
        }
        fn reserve_then_reconcile_tier2_bills_real_usage_and_marks_warm() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r = reserve(e.ctx(), &b, req("bob", 2, 1_000), WALL, 1_000, FOLD_AFTER).expect("admitted");
            let usd = tier2_usd_micros(100, 40, 10, 3_000_000, 15_000_000, 1_000_000);
            reconcile(
                e.ctx(),
                &b,
                r,
                ReconcileOutcome::Tier2 {
                    input_tokens: 100,
                    output_tokens: 40,
                    cache_read_tokens: 10,
                    usd_micros: usd,
                },
                WALL,
                1_500,
                FOLD_AFTER,
            )
            .expect("reconciles");
            let end = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&end, "spentUsdMicros"), usd);
            let row = e.object_get("ws/b/ledger/1", &owner_p("alice")).expect("row exists");
            assert_eq!(row.str_of("usdMicros"), Some(usd.to_string().as_str()));
            assert_eq!(row.str_of("estimate"), Some("false"));
            assert_eq!(row.str_of("cacheState"), Some("warm"));
            assert_eq!(row.str_of("inputTokens"), Some("100"));
        }
        crate::tests::test_support::run_cases!(
            reserve_then_reconcile_tier0_never_tracks_usd,
            reserve_then_reconcile_tier1_bills_the_estimate,
            tier2_arithmetic_matches_the_consumer_fixture,
            reserve_then_reconcile_tier2_bills_real_usage_and_marks_warm,
        );
    }

    #[test]
    fn reserve_then_reconcile_tier2_cases() {
        fn reserve_then_reconcile_tier2_no_usage_block_bills_the_estimate() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r = reserve(e.ctx(), &b, req("bob", 2, 777), WALL, 1_000, FOLD_AFTER).expect("admitted");
            reconcile(e.ctx(), &b, r, ReconcileOutcome::Tier2NoUsage, WALL, 1_500, FOLD_AFTER).expect("reconciles");
            let row = e.object_get("ws/b/ledger/1", &owner_p("alice")).expect("row exists");
            assert_eq!(row.str_of("usdMicros"), Some("777"));
            assert_eq!(row.str_of("estimate"), Some("true"));
            assert_eq!(row.str_of("cacheState"), Some("unknown"));
        }
        fn reserve_then_reconcile_failed_bills_the_estimate_conservatively() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r = reserve(e.ctx(), &b, req("bob", 1, 333), WALL, 1_000, FOLD_AFTER).expect("admitted");
            reconcile(e.ctx(), &b, r, ReconcileOutcome::Failed, WALL, 1_500, FOLD_AFTER).expect("reconciles");
            let end = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&end, "spentUsdMicros"), 333);
        }
        fn reconcile_is_idempotent_a_reconciled_row_is_never_rewritten() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r = reserve(e.ctx(), &b, req("bob", 2, 500), WALL, 1_000, FOLD_AFTER).expect("admitted");
            let r2 = Reservation { seq: r.seq, ..r.clone() };
            reconcile(
                e.ctx(),
                &b,
                r,
                ReconcileOutcome::Tier2 { input_tokens: 1, output_tokens: 1, cache_read_tokens: 0, usd_micros: 200 },
                WALL,
                1_500,
                FOLD_AFTER,
            )
            .expect("first reconcile");
            let row1 = e.object_get("ws/b/ledger/1", &owner_p("alice")).expect("row exists");
            let end1 = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&end1, "spentUsdMicros"), 200, "first reconcile bills the real usage");

            // I-2 (the reviewer's PE probe): a second
            // reconcile attempt for the SAME reservation (a retry — the caller
            // never saw the first call's own success) must be a true no-op on
            // BOTH the row and totals, for ANY `actual` — not only when it
            // happens to coincide with the first call's figure. Arriving with a
            // DIFFERENT actual (999, not 200) is exactly what the OLD code got
            // wrong: `openReservations["1"]` was already removed by the first
            // reconcile, so a retry re-entered the "already folded" correction
            // branch and applied `999 - 500 = +499` on top of 200, landing on
            // 699 — silently wrong, in either direction, whenever the retry's
            // `actual` differs from the very first call's.
            reconcile(
                e.ctx(),
                &b,
                r2,
                ReconcileOutcome::Tier2 { input_tokens: 9, output_tokens: 9, cache_read_tokens: 0, usd_micros: 999 },
                WALL,
                9_999,
                FOLD_AFTER,
            )
            .expect("second reconcile is a no-op");
            let row2 = e.object_get("ws/b/ledger/1", &owner_p("alice")).expect("row exists");
            assert_eq!(row1, row2, "the row is left byte-identical");
            let end2 = read_totals(&e, "ws/b", "alice");
            assert_eq!(
                json_dec0(&end2, "spentUsdMicros"),
                200,
                "a reconciled row's second reconcile must be a true no-op on totals for ANY actual, \
                 not just a coincidentally-equal one"
            );
        }
        /// a reservation that
        /// was already folded (its estimate banked as a PLACEHOLDER, its row
        /// stamped `folded`/`foldedAt`, no `reconciledAt`) must still receive its
        /// one real reconcile — the row ends up with the REAL usage, not stuck at
        /// the folded estimate.
        fn reconcile_after_fold_writes_the_row_with_the_real_usage_not_the_folded_estimate() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r = reserve(e.ctx(), &b, req("bob", 2, 500), WALL, 0, FOLD_AFTER).expect("admitted");
            // A later reserve, at/after the fold horizon, folds seq 1: 500 (the
            // estimate) moves reserved -> spent, banked as a placeholder.
            reserve(e.ctx(), &b, req("carol", 0, 0), WALL, FOLD_AFTER, FOLD_AFTER).expect("folds seq 1");
            let mid = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&mid, "spentUsdMicros"), 500, "the fold banked the estimate as a placeholder");
            let folded_row = e.object_get("ws/b/ledger/1", &owner_p("alice")).expect("row exists");
            assert!(!folded_row.contains_key("reconciledAt"), "a folded row is not yet terminal");

            // The original call finally reconciles, arriving late, with the REAL
            // usage (200) — lower than the 500 estimate the fold banked.
            reconcile(
                e.ctx(),
                &b,
                r,
                ReconcileOutcome::Tier2 { input_tokens: 5, output_tokens: 5, cache_read_tokens: 0, usd_micros: 200 },
                WALL,
                FOLD_AFTER + 10,
                FOLD_AFTER,
            )
            .expect("reconciles");
            let end = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&end, "spentUsdMicros"), 200, "corrected down to the real usage");

            let row = e.object_get("ws/b/ledger/1", &owner_p("alice")).expect("row exists");
            assert_eq!(row.str_of("usdMicros"), Some("200"), "the REAL usage, not the folded estimate");
            assert_eq!(row.str_of("estimate"), Some("false"));
            assert_eq!(row.str_of("inputTokens"), Some("5"));
            assert!(row.contains_key("reconciledAt"), "the one real reconcile has now landed");
            assert_eq!(row.str_of("folded"), Some("true"), "the fold's own stamp is carried, not erased");
        }
        crate::tests::test_support::run_cases!(
            reserve_then_reconcile_tier2_no_usage_block_bills_the_estimate,
            reserve_then_reconcile_failed_bills_the_estimate_conservatively,
            reconcile_is_idempotent_a_reconciled_row_is_never_rewritten,
            reconcile_after_fold_writes_the_row_with_the_real_usage_not_the_folded_estimate,
        );
    }

    #[test]
    fn reconcile_after_fold_applies_cases() {
        /// A reservation that
        /// has already been folded (its `openReservations` entry removed, its
        /// estimate already banked from reserved to spent) must be reconciled
        /// exactly ONCE for real money. `reconcile` must not apply its
        /// totals deltas unconditionally, or the SAME call is banked twice —
        /// once by the fold, once by the reconcile that arrives after it.
        fn reconcile_after_fold_applies_only_the_correction_not_a_second_charge() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r = reserve(e.ctx(), &b, req("bob", 1, 500), WALL, 0, FOLD_AFTER).expect("admitted");
            // A later reserve, at/after the fold horizon, folds seq 1: 500 moves
            // reserved -> spent, banked at the (only figure available) estimate.
            reserve(e.ctx(), &b, req("carol", 0, 0), WALL, FOLD_AFTER, FOLD_AFTER).expect("folds seq 1");
            let mid = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&mid, "spentUsdMicros"), 500, "the fold banked the estimate");

            // The original call finally reconciles, arriving late, at the SAME
            // estimate (Tier1 always bills the estimate as `actual`) — this must
            // be a zero correction, not a second full charge.
            reconcile(e.ctx(), &b, r, ReconcileOutcome::Tier1, WALL, FOLD_AFTER + 10, FOLD_AFTER).expect("reconciles");
            let end = read_totals(&e, "ws/b", "alice");
            assert_eq!(
                json_dec0(&end, "spentUsdMicros"),
                500,
                "ONE call must bank ONE charge; the fold already banked it, so a same-estimate \
                 reconcile must apply a zero correction, not double-bill"
            );
        }
        /// I1: the row's birth `$policy`/`$owner` — ADR-0087's
        /// birth idiom, and D6's "the birth `$policy`, owner-only mutability …
        /// unchanged" sentence — had ZERO test surface before this. Pinned by
        /// reading the row back through the host's ordinary `object_owner`/
        /// `object_own_policy_raw` (the SAME accessors `resolve_budget` itself
        /// uses on `state`), never by reaching into `birth_row`'s internals.
        fn ledger_row_is_born_with_state_owner_and_state_read_matchers_write_delete_owner_only() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            reserve(e.ctx(), &b, req("bob", 1, 500), WALL, 1_000, FOLD_AFTER).expect("admitted");

            let owner = e.ctx().object_owner("ws/b/ledger/1").unwrap().expect("the row has an $owner");
            assert_eq!(owner, "alice", "the row's $owner is state's own $owner (first-writer-owns)");

            let policy_raw =
                e.ctx().object_own_policy_raw("ws/b/ledger/1").expect("readable").expect("the row has its own $policy");
            let policy: ObjectPolicyRecord = serde_json::from_str(&policy_raw).expect("the row's $policy parses");
            assert_eq!(
                policy.read,
                vec!["public".to_string()],
                "the row's read matchers are state's own $policy.read at birth (the seed's)"
            );
            assert_eq!(policy.write, vec!["owner".to_string()], "the row's write is owner-only");
            assert_eq!(policy.delete, vec!["owner".to_string()], "the row's delete is owner-only");
        }
        fn reserve_refuses_root_call_ceiling() {
            let e = exec();
            let mut attrs = BTreeMap::new();
            attrs.insert("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))));
            attrs.insert("ceilingCalls".to_string(), serde_json::Value::from("1".to_string()));
            seed_state(&e, "ws/b", "alice", attrs);
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            reserve(e.ctx(), &b, req("bob", 0, 0), WALL, 1_000, FOLD_AFTER).expect("first call admitted");
            let err = reserve(e.ctx(), &b, req("bob", 0, 0), WALL, 1_000, FOLD_AFTER).expect_err("second call refused");
            assert_eq!(refused_code(&err), BUDGET_EXHAUSTED);
        }
        fn reserve_refuses_root_usd_ceiling() {
            let e = exec();
            let mut attrs = BTreeMap::new();
            attrs.insert("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))));
            attrs.insert("ceilingUsdMicros".to_string(), serde_json::Value::from("1000".to_string()));
            seed_state(&e, "ws/b", "alice", attrs);
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let err =
                reserve(e.ctx(), &b, req("bob", 1, 1_001), WALL, 1_000, FOLD_AFTER).expect_err("over root ceiling");
            assert_eq!(refused_code(&err), BUDGET_EXHAUSTED);
        }
        crate::tests::test_support::run_cases!(
            reconcile_after_fold_applies_only_the_correction_not_a_second_charge,
            ledger_row_is_born_with_state_owner_and_state_read_matchers_write_delete_owner_only,
            reserve_refuses_root_call_ceiling,
            reserve_refuses_root_usd_ceiling,
        );
    }

    /// A stored `state` policy that names no reader admits its owner alone, and its rows say so.
    #[test]
    fn a_ledger_row_of_a_state_without_readers_is_born_owner_only() {
        use crate::store::Store;
        let owner_only = vec!["owner".to_string()];
        let listed = vec!["sub:a".to_string(), "owner".to_string()];
        let cases = [
            ("read left out", json!({"write": ["owner"], "delete": ["owner"]}), &owner_only),
            ("read empty", json!({"read": [], "write": ["owner"], "delete": ["owner"]}), &owner_only),
            ("read listed", json!({"read": ["sub:a", "owner"], "write": ["owner"], "delete": ["owner"]}), &listed),
        ];
        let mut failed = Vec::new();
        for (case, state_policy, row_read) in cases {
            let store = Arc::new(MemStore::new());
            let e = WasmtimeExecutor::new(store.clone()).expect("executor");
            let attrs = BTreeMap::from([
                ("$owner".to_string(), Value::from("alice")),
                ("$policy".to_string(), Value::from(state_policy.to_string())),
                ("totals".to_string(), Value::from(totals_str(&base_totals(0)))),
            ]);
            store.put_attrs("ws/b/state", &attrs).expect("plant state");
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            if let Err(err) = reserve(e.ctx(), &b, req("bob", 1, 500), WALL, 1_000, FOLD_AFTER) {
                failed.push(format!("{case}: not reserved: {err:?}"));
                continue;
            }
            let raw = e.ctx().object_own_policy_raw("ws/b/ledger/1").expect("readable").expect("the row has a $policy");
            let row: ObjectPolicyRecord = serde_json::from_str(&raw).expect("the row's $policy parses");
            if row.read != *row_read || row.write != owner_only || row.delete != owner_only {
                failed.push(format!("{case}: the row holds {raw}"));
            }
        }
        assert!(failed.is_empty(), "{}", failed.join("\n"));
    }

    #[test]
    fn reserve_admits_the_root_cases() {
        /// An estimate exactly AT the root ceiling must be admitted, not refused. The N+1 case
        /// (`reserve_refuses_root_usd_ceiling`) alone lets a `> cu` → `>= cu` mutation of the check survive.
        fn reserve_admits_the_root_usd_ceiling_exactly_at_the_boundary() {
            let e = exec();
            let mut attrs = BTreeMap::new();
            attrs.insert("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))));
            attrs.insert("ceilingUsdMicros".to_string(), serde_json::Value::from("1000".to_string()));
            seed_state(&e, "ws/b", "alice", attrs);
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r = reserve(e.ctx(), &b, req("bob", 1, 1_000), WALL, 1_000, FOLD_AFTER)
                .expect("an estimate exactly AT the ceiling is admitted, not refused");
            assert_eq!(r.estimate_usd_micros, 1_000);
        }
        /// the HOST's own admission formula
        /// already reads `spent + reserved + estimate` against the ceiling — this
        /// pins it with a LIVE reservation already open, not just spent history.
        /// (The consumer's own writer omitting `reservedUsdMicros` from its own
        /// admission check is a SEPARATE defect, dispatched separately — this
        /// test only verifies and pins the host's own half.)
        ///
        /// The SAME property, for the SUB-ceiling's
        /// own `s_reserved` term — a live per-subject reservation must count
        /// against `subCeilings[principal]` too, not just that subject's spend
        /// history. Root headroom is left wide open here so only the sub-ceiling
        /// comparison can refuse.
        fn reserve_admission_counts_a_live_reservation_not_just_spent() {
            let e = exec();
            let mut attrs = BTreeMap::new();
            let mut totals = base_totals(0);
            totals["reservedUsdMicros"] = Value::String("900".to_string());
            attrs.insert("totals".to_string(), serde_json::Value::from(totals.to_string()));
            attrs.insert("ceilingUsdMicros".to_string(), serde_json::Value::from("1000".to_string()));
            seed_state(&e, "ws/b", "alice", attrs);
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            // 0 spent + 900 already reserved + 200 this call's own estimate =
            // 1,100 > 1,000: must refuse even though NOTHING has been spent yet.
            let err = reserve(e.ctx(), &b, req("bob", 1, 200), WALL, 1_000, FOLD_AFTER)
                .expect_err("a live reservation must count against the ceiling, not just spend history");
            assert_eq!(refused_code(&err), BUDGET_EXHAUSTED);
            // 0 + 900 + 100 = 1,000: exactly at the boundary, admitted.
            let ok = reserve(e.ctx(), &b, req("bob", 1, 100), WALL, 1_000, FOLD_AFTER)
                .expect("exactly at the boundary is admitted, not refused");
            assert_eq!(ok.estimate_usd_micros, 100);

            // The sub-ceiling half — root has ample headroom (10,000,000),
            // bob's own sub-ceiling is 1,000 and bob already has 900 LIVE
            // reserved (spent: 0), nothing settled yet.
            let mut sub_attrs = BTreeMap::new();
            let mut sub_totals = base_totals(0);
            sub_totals["bySubject"] = json!({"bob": {"reservedUsdMicros": "900", "spentUsdMicros": "0"}});
            sub_attrs.insert("totals".to_string(), serde_json::Value::from(sub_totals.to_string()));
            sub_attrs.insert("ceilingUsdMicros".to_string(), serde_json::Value::from("10000000".to_string()));
            sub_attrs.insert(
                "subCeilings".to_string(),
                serde_json::Value::from(json!({"bob": {"ceilingUsdMicros": "1000"}}).to_string()),
            );
            seed_state(&e, "ws/sub", "alice", sub_attrs);
            let sub_b = resolve_budget(e.ctx(), Some("ws/sub"), "alice").expect("resolves");
            let err = reserve(e.ctx(), &sub_b, req("bob", 1, 200), WALL, 1_000, FOLD_AFTER)
                .expect_err("bob's live 900 + this 200 = 1,100 > his 1,000 sub-ceiling, even though nothing is spent");
            assert_eq!(refused_code(&err), BUDGET_EXHAUSTED);
            let ok = reserve(e.ctx(), &sub_b, req("bob", 1, 100), WALL, 1_000, FOLD_AFTER)
                .expect("bob's live 900 + this 100 = 1,000, exactly at his sub-ceiling: admitted");
            assert_eq!(ok.estimate_usd_micros, 100);
        }
        fn reserve_refuses_subject_sub_ceiling_while_root_has_headroom() {
            let e = exec();
            let mut attrs = BTreeMap::new();
            attrs.insert("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))));
            attrs.insert("ceilingUsdMicros".to_string(), serde_json::Value::from("1_000_000".replace('_', "")));
            attrs.insert(
                "subCeilings".to_string(),
                serde_json::Value::from(json!({"bob": {"ceilingUsdMicros": "100"}}).to_string()),
            );
            seed_state(&e, "ws/b", "alice", attrs);
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let err = reserve(e.ctx(), &b, req("bob", 1, 101), WALL, 1_000, FOLD_AFTER)
                .expect_err("over subject sub-ceiling");
            assert_eq!(refused_code(&err), BUDGET_EXHAUSTED);
        }
        fn reserve_admits_a_different_subject_when_root_far_from_exhausted() {
            let e = exec();
            let mut attrs = BTreeMap::new();
            attrs.insert("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))));
            attrs.insert("ceilingUsdMicros".to_string(), serde_json::Value::from("1000000".to_string()));
            attrs.insert(
                "subCeilings".to_string(),
                serde_json::Value::from(json!({"bob": {"ceilingUsdMicros": "100"}}).to_string()),
            );
            seed_state(&e, "ws/b", "alice", attrs);
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            // carol has no subCeilings entry -> bounded by root only.
            assert!(reserve(e.ctx(), &b, req("carol", 1, 5_000), WALL, 1_000, FOLD_AFTER).is_ok());
        }
        crate::tests::test_support::run_cases!(
            reserve_admits_the_root_usd_ceiling_exactly_at_the_boundary,
            reserve_admission_counts_a_live_reservation_not_just_spent,
            reserve_refuses_subject_sub_ceiling_while_root_has_headroom,
            reserve_admits_a_different_subject_when_root_far_from_exhausted,
        );
    }

    // ---- #882: ceilings stored with the wrong shape fail closed -----------

    /// Seed a state with `totals` plus the given extra members, then `reserve`
    /// as bob at tier 1. Returns (result, stored totals string before, after).
    fn reserve_with(extra: Vec<(&str, Value)>) -> (Result<Reservation, InvokeError>, String, String) {
        reserve_with_tier(1, extra)
    }

    fn reserve_with_tier(tier: u8, extra: Vec<(&str, Value)>) -> (Result<Reservation, InvokeError>, String, String) {
        let e = exec();
        let mut attrs = BTreeMap::new();
        let t = totals_str(&base_totals(0));
        attrs.insert("totals".to_string(), Value::from(t.clone()));
        for (k, v) in extra {
            attrs.insert(k.to_string(), v);
        }
        seed_state(&e, "ws/b", "alice", attrs);
        let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
        let r = reserve(e.ctx(), &b, req("bob", tier, 10), WALL, 1_000, FOLD_AFTER);
        let after = e.object_get("ws/b/state", &owner_p("alice")).expect("state").str_of("totals").unwrap().to_string();
        (r, t, after)
    }

    fn assert_unconfigured_naming(case: &str, member: &str, got: (Result<Reservation, InvokeError>, String, String)) {
        let (r, before, after) = got;
        match r {
            Err(InvokeError::Refused { code, detail }) => {
                assert_eq!(code, BUDGET_UNCONFIGURED, "{case}: {detail}");
                assert!(detail.contains(member), "{case}: detail {detail:?} must name {member}");
            }
            other => panic!("{case}: expected budget-unconfigured, got {other:?}"),
        }
        assert_eq!(before, after, "{case}: a refused reserve must write nothing");
    }

    #[test]
    fn reserve_converse_root_exhausted_cases() {
        fn reserve_converse_root_exhausted_before_subject() {
            let e = exec();
            let mut attrs = BTreeMap::new();
            attrs.insert("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))));
            attrs.insert("ceilingUsdMicros".to_string(), serde_json::Value::from("100".to_string()));
            attrs.insert(
                "subCeilings".to_string(),
                serde_json::Value::from(json!({"bob": {"ceilingUsdMicros": "1000000"}}).to_string()),
            );
            seed_state(&e, "ws/b", "alice", attrs);
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let err = reserve(e.ctx(), &b, req("bob", 1, 101), WALL, 1_000, FOLD_AFTER)
                .expect_err("over root, under subject");
            assert_eq!(refused_code(&err), BUDGET_EXHAUSTED);
        }
        fn reserve_refuses_a_root_member_stored_with_the_wrong_shape() {
            let bad: Vec<(&str, Value)> = vec![
                ("number", json!(5_000_000)),
                ("unparseable", json!("5e6")),
                ("signed", json!("-1")),
                ("empty", json!("")),
                ("bool", json!(true)),
                ("object", json!({"a": "1"})),
                ("array", json!(["1"])),
            ];
            for member in ["ceilingCalls", "ceilingUsdMicros", "periodSeconds"] {
                for (label, v) in &bad {
                    let case = format!("{member} as {label}");
                    assert_unconfigured_naming(&case, member, reserve_with(vec![(member, v.clone())]));
                }
            }
        }
        fn reserve_refuses_a_malformed_ceiling_at_tier_zero_too() {
            assert_unconfigured_naming(
                "tier 0",
                "ceilingUsdMicros",
                reserve_with_tier(0, vec![("ceilingUsdMicros", json!(5))]),
            );
            let sub = Value::from(json!({"bob": {"ceilingUsdMicros": 100}}).to_string());
            assert_unconfigured_naming(
                "tier 0 sub",
                "subCeilings entry",
                reserve_with_tier(0, vec![("subCeilings", sub)]),
            );
        }
        fn reserve_refuses_a_period_that_overflows_the_rollover_arithmetic() {
            let huge = json!("42535295865117307932921825928971026432"); // 2^125
            assert_unconfigured_naming("overflow", "periodSeconds", reserve_with(vec![("periodSeconds", huge)]));
        }
        crate::tests::test_support::run_cases!(
            reserve_converse_root_exhausted_before_subject,
            reserve_refuses_a_root_member_stored_with_the_wrong_shape,
            reserve_refuses_a_malformed_ceiling_at_tier_zero_too,
            reserve_refuses_a_period_that_overflows_the_rollover_arithmetic,
        );
    }

    #[test]
    fn reserve_refuses_a_period_cases() {
        fn reserve_refuses_a_period_start_that_overflows_the_rollover_arithmetic() {
            let e = exec();
            let mut attrs = BTreeMap::new();
            attrs.insert("totals".to_string(), Value::from(totals_str(&base_totals(u128::MAX - 5))));
            attrs.insert("periodSeconds".to_string(), json!("10"));
            let t = attrs.get("totals").and_then(|v| v.as_str()).unwrap().to_string();
            seed_state(&e, "ws/b", "alice", attrs);
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r = reserve(e.ctx(), &b, req("bob", 1, 10), WALL, 1_000, FOLD_AFTER);
            let after =
                e.object_get("ws/b/state", &owner_p("alice")).expect("state").str_of("totals").unwrap().to_string();
            assert_unconfigured_naming("period start", "overflow", (r, t, after));
        }
        fn reserve_admits_a_zero_period_without_rolling() {
            let (r, _, after) = reserve_with(vec![("periodSeconds", json!("0"))]);
            r.expect("periodSeconds 0 means no period");
            let v: Value = serde_json::from_str(&after).unwrap();
            assert_eq!(v["periodStart"], json!("0"));
            assert!(v.get("lastPeriodSpentUsdMicros").is_none());
        }
        fn reserve_refuses_malformed_sub_ceilings() {
            let bad: Vec<(&str, Value, &str)> = vec![
                ("non-string", json!({"bob": {"ceilingUsdMicros": "100"}}), "subCeilings"),
                ("non-json text", json!("not json"), "subCeilings"),
                ("json non-object", json!("[1,2]"), "subCeilings"),
                ("caller entry non-object", json!(json!({"bob": "100"}).to_string()), "subCeilings"),
                (
                    "caller ceiling number",
                    json!(json!({"bob": {"ceilingUsdMicros": 100}}).to_string()),
                    "ceilingUsdMicros",
                ),
                (
                    "caller ceiling bad string",
                    json!(json!({"bob": {"ceilingUsdMicros": "-1"}}).to_string()),
                    "ceilingUsdMicros",
                ),
            ];
            for (label, v, member) in bad {
                assert_unconfigured_naming(label, member, reserve_with(vec![("subCeilings", v)]));
            }
        }
        fn reserve_still_admits_absent_and_ignorable_ceiling_members() {
            let sc = |v: Value| Value::from(v.to_string());
            let (r, _, _) = reserve_with(vec![]);
            r.expect("absent members mean no ceiling");
            let (r, _, _) = reserve_with(vec![("subCeilings", sc(json!({"bob": {}})))]);
            r.expect("caller entry without ceilingUsdMicros means no sub-ceiling");
            let (r, _, _) =
                reserve_with(vec![("subCeilings", sc(json!({"carol": "junk", "dave": {"ceilingUsdMicros": 7}})))]);
            r.expect("a malformed entry for another principal is not inspected");
        }
        crate::tests::test_support::run_cases!(
            reserve_refuses_a_period_start_that_overflows_the_rollover_arithmetic,
            reserve_admits_a_zero_period_without_rolling,
            reserve_refuses_malformed_sub_ceilings,
            reserve_still_admits_absent_and_ignorable_ceiling_members,
        );
    }

    // ---- #886: `totals` sub-members stored with the wrong shape fail closed ----

    /// `reserve_with`, but with the whole `totals` envelope supplied (stored as a JSON
    /// string whose members are real JSON values, as an embedder might write them).
    fn reserve_totals(t: Value) -> (Result<Reservation, InvokeError>, String, String) {
        let e = exec();
        let t = t.to_string();
        seed_state(&e, "ws/b", "alice", BTreeMap::from([("totals".to_string(), Value::from(t.clone()))]));
        let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
        let r = reserve(e.ctx(), &b, req("bob", 1, 10), WALL, 1_000, FOLD_AFTER);
        let after = e.object_get("ws/b/state", &owner_p("alice")).expect("state").str_of("totals").unwrap().to_string();
        (r, t, after)
    }

    /// `base_totals` with `members` merged in.
    fn totals_with(members: Vec<(&str, Value)>) -> Value {
        let mut t = base_totals(0);
        for (k, v) in members {
            t[k] = v;
        }
        t
    }

    /// Values that are not a decimal-integer string.
    fn not_decimal_strings() -> Vec<(&'static str, Value)> {
        vec![
            ("number", json!(5)),
            ("unparseable", json!("5e6")),
            ("signed", json!("-1")),
            ("empty", json!("")),
            ("bool", json!(true)),
            ("null", Value::Null),
            ("object", json!({"a": "1"})),
            ("array", json!(["1"])),
        ]
    }

    #[test]
    fn reserve_still_enforces_well_cases() {
        fn reserve_still_enforces_well_formed_string_ceilings() {
            let (r, _, _) = reserve_with(vec![("ceilingCalls", json!("0"))]);
            assert_eq!(refused_code(&r.unwrap_err()), BUDGET_EXHAUSTED);
            let (r, _, _) = reserve_with(vec![("ceilingUsdMicros", json!("5"))]);
            assert_eq!(refused_code(&r.unwrap_err()), BUDGET_EXHAUSTED);
            let sub = Value::from(json!({"bob": {"ceilingUsdMicros": "5"}}).to_string());
            let (r, _, _) = reserve_with(vec![("subCeilings", sub)]);
            assert_eq!(refused_code(&r.unwrap_err()), BUDGET_EXHAUSTED);
        }
        fn reserve_refuses_a_malformed_root_accrual_member() {
            for member in ["spentUsdMicros", "reservedUsdMicros", "calls", "lastPeriodSpentUsdMicros"] {
                for (label, v) in not_decimal_strings() {
                    let case = format!("{member} as {label}");
                    assert_unconfigured_naming(&case, member, reserve_totals(totals_with(vec![(member, v)])));
                }
            }
        }
        fn reserve_refuses_a_malformed_container_member() {
            for member in ["bySubject", "openReservations", "foldedReservations"] {
                for (label, v) in
                    [("string", json!("x")), ("number", json!(5)), ("array", json!([])), ("null", Value::Null)]
                {
                    let case = format!("{member} as {label}");
                    assert_unconfigured_naming(&case, member, reserve_totals(totals_with(vec![(member, v)])));
                }
            }
        }
        fn reserve_refuses_a_malformed_by_subject_entry_for_the_caller_or_another_principal() {
            // "bob" is the caller; "carol" is another principal whose entry reserve never touches.
            for principal in ["bob", "carol"] {
                for (label, v) in
                    [("string", json!("x")), ("number", json!(5)), ("array", json!([])), ("null", Value::Null)]
                {
                    let case = format!("bySubject.{principal} as {label}");
                    let t = totals_with(vec![("bySubject", json!({ principal: v }))]);
                    assert_unconfigured_naming(&case, "bySubject", reserve_totals(t));
                }
                for member in ["spentUsdMicros", "reservedUsdMicros", "calls"] {
                    for (label, v) in not_decimal_strings() {
                        let case = format!("bySubject.{principal}.{member} as {label}");
                        let t = totals_with(vec![("bySubject", json!({ principal: { member: v } }))]);
                        assert_unconfigured_naming(&case, "bySubject", reserve_totals(t));
                    }
                }
            }
        }
        crate::tests::test_support::run_cases!(
            reserve_still_enforces_well_formed_string_ceilings,
            reserve_refuses_a_malformed_root_accrual_member,
            reserve_refuses_a_malformed_container_member,
            reserve_refuses_a_malformed_by_subject_entry_for_the_caller_or_another_principal,
        );
    }

    /// Reserve once against good totals, replace the stored `totals` with `corrupt`
    /// (the embedder's own write), then reconcile. Returns (result, corrupt string, after).
    fn reconcile_over(corrupt: Value) -> (Result<(), InvokeError>, String, String) {
        let e = exec();
        seed_state(
            &e,
            "ws/b",
            "alice",
            BTreeMap::from([("totals".to_string(), Value::from(totals_str(&base_totals(0))))]),
        );
        let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
        let r = reserve(e.ctx(), &b, req("bob", 1, 10), WALL, 1_000, FOLD_AFTER).expect("admitted");
        let corrupt = corrupt.to_string();
        let mut attrs = e.object_get("ws/b/state", &owner_p("alice")).expect("state");
        attrs.insert("totals".to_string(), Value::from(corrupt.clone()));
        e.object_put("ws/b/state", &owner_p("alice"), attrs, None).expect("embedder write");
        let res = reconcile(e.ctx(), &b, r, ReconcileOutcome::Tier1, WALL, 1_500, FOLD_AFTER);
        let after = e.object_get("ws/b/state", &owner_p("alice")).expect("state").str_of("totals").unwrap().to_string();
        (res, corrupt, after)
    }

    #[test]
    fn reserve_refuses_a_malformed_cases() {
        fn reserve_refuses_a_malformed_open_or_folded_reservation_entry() {
            let open_ok = || json!({"principal": "carol", "usdMicros": "4", "reservedAt": "999"});
            let folded_ok = || json!({"estimate": "4", "banked": "4", "foldedAt": "999"});
            for (label, v) in
                [("string", json!("x")), ("number", json!(5)), ("array", json!([])), ("null", Value::Null)]
            {
                let t = totals_with(vec![("openReservations", json!({"7": v.clone()}))]);
                assert_unconfigured_naming(&format!("open entry as {label}"), "openReservations", reserve_totals(t));
                let t = totals_with(vec![("foldedReservations", json!({"7": v}))]);
                assert_unconfigured_naming(
                    &format!("folded entry as {label}"),
                    "foldedReservations",
                    reserve_totals(t),
                );
            }
            for member in ["usdMicros", "reservedAt"] {
                for (label, v) in not_decimal_strings() {
                    let mut entry = open_ok();
                    entry[member] = v;
                    let t = totals_with(vec![("openReservations", json!({"7": entry}))]);
                    assert_unconfigured_naming(
                        &format!("open.{member} as {label}"),
                        "openReservations",
                        reserve_totals(t),
                    );
                }
            }
            for member in ["banked", "foldedAt"] {
                for (label, v) in not_decimal_strings() {
                    let mut entry = folded_ok();
                    entry[member] = v;
                    let t = totals_with(vec![("foldedReservations", json!({"7": entry}))]);
                    assert_unconfigured_naming(
                        &format!("folded.{member} as {label}"),
                        "foldedReservations",
                        reserve_totals(t),
                    );
                }
            }
        }
        fn reserve_still_admits_absent_accrual_members_and_reads_them_as_zero() {
            let (r, _, after) = reserve_totals(base_totals(0));
            r.expect("a first touch with no accrual members is legitimate");
            let v: Value = serde_json::from_str(&after).unwrap();
            assert_eq!(v["calls"], json!("1"));
            assert_eq!(v["spentUsdMicros"].as_str().unwrap_or("0"), "0");
            // Present containers with no entries, and entries with absent members, are fine too.
            let t = totals_with(vec![
                ("bySubject", json!({"bob": {}, "carol": {}})),
                ("openReservations", json!({})),
                ("foldedReservations", json!({})),
            ]);
            reserve_totals(t).0.expect("empty containers / entries read as zero");
        }
        fn a_well_formed_envelope_reserves_and_carries_unknown_members_through() {
            let t = totals_with(vec![
                ("x", json!("1")),
                ("calls", json!("2")),
                ("spentUsdMicros", json!("5")),
                ("reservedUsdMicros", json!("4")),
                ("nextLedgerSeq", json!("8")),
                (
                    "bySubject",
                    json!({
                        "bob": {"spentUsdMicros": "3", "calls": "1", "reservedUsdMicros": "0", "zzz": "kept"},
                        "carol": {"spentUsdMicros": "2", "extra": {"n": 1}},
                    }),
                ),
                (
                    "openReservations",
                    json!({"7": {"principal": "carol", "usdMicros": "4", "reservedAt": "999", "note": "kept"}}),
                ),
                (
                    "foldedReservations",
                    json!({"3": {"estimate": "4", "banked": "4", "foldedAt": "999", "note": "kept"}}),
                ),
            ]);
            let (r, _, after) = reserve_totals(t);
            r.expect("a well-formed envelope is admitted");
            let v: Value = serde_json::from_str(&after).unwrap();
            assert_eq!(v["calls"], json!("3"));
            assert_eq!(v["spentUsdMicros"], json!("5"));
            assert_eq!(v["reservedUsdMicros"], json!("14"));
            assert_eq!(v["x"], json!("1"));
            assert_eq!(v["bySubject"]["bob"]["zzz"], json!("kept"));
            assert_eq!(v["bySubject"]["bob"]["spentUsdMicros"], json!("3"));
            assert_eq!(v["bySubject"]["carol"]["extra"], json!({"n": 1}));
            assert_eq!(v["openReservations"]["7"]["note"], json!("kept"));
            assert_eq!(v["foldedReservations"]["3"]["note"], json!("kept"));
        }
        fn reconcile_over_a_malformed_envelope_writes_nothing_and_refuses() {
            let open = json!({"1": {"principal": "bob", "usdMicros": "10", "reservedAt": "1000"}});
            let cases: Vec<(&str, Value)> = vec![
                (
                    "root spent as number",
                    json!({"periodStart": "0", "nextLedgerSeq": "2", "spentUsdMicros": 5, "openReservations": open}),
                ),
                (
                    "root reserved as bad string",
                    json!({"periodStart": "0", "nextLedgerSeq": "2", "reservedUsdMicros": "-1", "openReservations": open}),
                ),
                (
                    "bySubject not an object",
                    json!({"periodStart": "0", "nextLedgerSeq": "2", "bySubject": "x", "openReservations": open}),
                ),
                (
                    "other principal's entry malformed",
                    json!({"periodStart": "0", "nextLedgerSeq": "2", "bySubject": {"carol": {"spentUsdMicros": 5}}, "openReservations": open}),
                ),
                (
                    "open entry malformed",
                    json!({"periodStart": "0", "nextLedgerSeq": "2", "openReservations": {"1": {"principal": "bob", "usdMicros": 10, "reservedAt": "1000"}}}),
                ),
                (
                    "folded entry malformed",
                    json!({"periodStart": "0", "nextLedgerSeq": "2", "openReservations": open, "foldedReservations": {"9": {"banked": 4, "foldedAt": "999"}}}),
                ),
                (
                    "open entry without principal",
                    json!({"periodStart": "0", "nextLedgerSeq": "2", "openReservations": {"1": {"usdMicros": "10", "reservedAt": "1000"}}}),
                ),
                (
                    "open entry principal not a string",
                    json!({"periodStart": "0", "nextLedgerSeq": "2", "openReservations": {"1": {"principal": 5, "usdMicros": "10", "reservedAt": "1000"}}}),
                ),
                (
                    "periodStart corrupted after resolve",
                    json!({"periodStart": 0, "nextLedgerSeq": "2", "openReservations": open}),
                ),
                ("nextLedgerSeq missing after resolve", json!({"periodStart": "0", "openReservations": open})),
                (
                    "open seq key non-canonical",
                    json!({"periodStart": "0", "nextLedgerSeq": "2", "openReservations": {"007": {"principal": "bob", "usdMicros": "10", "reservedAt": "1000"}}}),
                ),
                (
                    "folded seq key not a number",
                    json!({"periodStart": "0", "nextLedgerSeq": "2", "openReservations": open, "foldedReservations": {"x": {"banked": "4", "foldedAt": "999"}}}),
                ),
            ];
            for (label, corrupt) in cases {
                let (res, before, after) = reconcile_over(corrupt);
                match res {
                    Err(InvokeError::Refused { code, .. }) => assert_eq!(code, BUDGET_UNCONFIGURED, "{label}"),
                    other => panic!("{label}: expected budget-unconfigured, got {other:?}"),
                }
                assert_eq!(
                    before, after,
                    "{label}: reconcile must not rewrite a malformed totals (the embedder's value survives)"
                );
            }
        }
        crate::tests::test_support::run_cases!(
            reserve_refuses_a_malformed_open_or_folded_reservation_entry,
            reserve_still_admits_absent_accrual_members_and_reads_them_as_zero,
            a_well_formed_envelope_reserves_and_carries_unknown_members_through,
            reconcile_over_a_malformed_envelope_writes_nothing_and_refuses,
        );
    }

    #[test]
    fn release_over_a_malformed_cases() {
        fn release_over_a_malformed_envelope_writes_no_totals_but_marks_the_row_first() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r = reserve(e.ctx(), &b, req("bob", 1, 10), WALL, 1_000, FOLD_AFTER).expect("admitted");
            let corrupt = json!({"periodStart": "0", "nextLedgerSeq": "2", "spentUsdMicros": 5}).to_string();
            let mut attrs = e.object_get("ws/b/state", &owner_p("alice")).expect("state");
            attrs.insert("totals".to_string(), Value::from(corrupt.clone()));
            e.object_put("ws/b/state", &owner_p("alice"), attrs, None).expect("embedder write");
            match release(e.ctx(), &b, &r, WALL, 1_500, FOLD_AFTER) {
                Err(InvokeError::Refused { code, .. }) => assert_eq!(code, BUDGET_UNCONFIGURED),
                other => panic!("expected budget-unconfigured, got {other:?}"),
            }
            let after =
                e.object_get("ws/b/state", &owner_p("alice")).expect("state").str_of("totals").unwrap().to_string();
            assert_eq!(after, corrupt, "release must not rewrite a malformed totals");
            let row = e.object_get(&format!("ws/b/ledger/{}", r.seq), &owner_p("alice")).expect("row");
            assert!(row.contains_key("releasedAt"), "row-first order: the row is marked released");
        }
        fn a_malformed_bysubject_detail_never_names_a_principal() {
            let t =
                json!({"periodStart": "0", "nextLedgerSeq": "1", "bySubject": {"carol-secret": {"spentUsdMicros": 5}}});
            let (r, _, _) = reserve_totals(t);
            match r {
                Err(InvokeError::Refused { detail, .. }) => {
                    assert!(!detail.contains("carol-secret"), "{detail}");
                    assert!(detail.contains("ws/b/state"), "{detail}");
                }
                other => panic!("expected refusal, got {other:?}"),
            }
        }
        fn reconcile_over_a_well_formed_envelope_carries_unknown_members_through() {
            let corrupt = json!({
                "periodStart": "0", "nextLedgerSeq": "2", "spentUsdMicros": "5", "reservedUsdMicros": "10", "x": "kept",
                "bySubject": {"bob": {"reservedUsdMicros": "10", "zzz": "kept"}},
                "openReservations": {"1": {"principal": "bob", "usdMicros": "10", "reservedAt": "1000"}},
            });
            let (res, _, after) = reconcile_over(corrupt);
            res.expect("a well-formed envelope reconciles");
            let v: Value = serde_json::from_str(&after).unwrap();
            assert_eq!(v["spentUsdMicros"], json!("15"));
            assert_eq!(v["reservedUsdMicros"], json!("0"));
            assert_eq!(v["x"], json!("kept"));
            assert_eq!(v["bySubject"]["bob"]["zzz"], json!("kept"));
        }
        fn rollover_snaps_to_the_grid_not_to_now() {
            let e = exec();
            let mut attrs = BTreeMap::new();
            // periodSeconds = 100; periodStart = 0; a stale seed several periods old.
            let mut totals = base_totals(0);
            totals["spentUsdMicros"] = Value::String("500".to_string());
            totals["calls"] = Value::String("3".to_string());
            totals["reservedUsdMicros"] = Value::String("50".to_string());
            totals["bySubject"] = json!({"bob": {"spentUsdMicros": "500", "calls": "3", "reservedUsdMicros": "50"}});
            attrs.insert("totals".to_string(), serde_json::Value::from(totals.to_string()));
            attrs.insert("periodSeconds".to_string(), serde_json::Value::from("100".to_string()));
            seed_state(&e, "ws/b", "alice", attrs);
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");

            // now = 250_500 ms => periods elapsed = 250500/100000 = 2 => new start = 200000.
            let r =
                reserve(e.ctx(), &b, req("bob", 0, 0), WALL, 250_500, FOLD_AFTER).expect("admitted, triggers rollover");
            let _ = r;
            let end = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&end, "periodStart"), 200_000);
            assert_eq!(json_dec0(&end, "lastPeriodSpentUsdMicros"), 500);
            assert_eq!(json_dec0(&end, "spentUsdMicros"), 0);
            // calls == 1: reset to 0 by rollover, then this reserve's own +1.
            assert_eq!(json_dec0(&end, "calls"), 1);
            // reservedUsdMicros carried (50) plus this reserve's own delta (0).
            assert_eq!(json_dec0(&end, "reservedUsdMicros"), 50);
            let bob = end.get("bySubject").unwrap().as_object().unwrap().get("bob").unwrap().as_object().unwrap();
            assert_eq!(json_dec0(bob, "spentUsdMicros"), 0);
            assert_eq!(json_dec0(bob, "calls"), 1);
            assert_eq!(json_dec0(bob, "reservedUsdMicros"), 50, "reserved is carried across rollover, never reset");
        }
        crate::tests::test_support::run_cases!(
            release_over_a_malformed_envelope_writes_no_totals_but_marks_the_row_first,
            a_malformed_bysubject_detail_never_names_a_principal,
            reconcile_over_a_well_formed_envelope_carries_unknown_members_through,
            rollover_snaps_to_the_grid_not_to_now,
        );
    }

    // ---- fold ------------------------------------------------------------

    #[test]
    fn fold_moves_spend_cases() {
        fn fold_moves_spend_and_stamps_a_present_row() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            // Reserve at t=0, never reconciled.
            let r = reserve(e.ctx(), &b, req("bob", 1, 250), WALL, 0, FOLD_AFTER).expect("admitted");
            let _ = r;
            // A later reserve, at t >= FOLD_AFTER, folds the expired entry.
            let r2 =
                reserve(e.ctx(), &b, req("carol", 0, 0), WALL, FOLD_AFTER, FOLD_AFTER).expect("admitted, folds seq 1");
            assert_eq!(r2.seq, 2);
            let end = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&end, "spentUsdMicros"), 250, "folded entry's usd moved reserved -> spent");
            assert_eq!(json_dec0(&end, "reservedUsdMicros"), 0);
            let open = end.get("openReservations").and_then(Value::as_object);
            assert!(open.map(|o| !o.contains_key("1")).unwrap_or(true), "folded entry removed from openReservations");

            // I-1: a folded row is NOT final — it carries
            // `folded`/`foldedAt` and the banked estimate, but NEVER
            // `reconciledAt`. That field is reserved for the one real reconcile
            // still to come.
            let row1 = e.object_get("ws/b/ledger/1", &owner_p("alice")).expect("row exists");
            assert!(!row1.contains_key("reconciledAt"), "a folded row is not yet terminal");
            assert!(row1.contains_key("foldedAt"));
            assert_eq!(row1.str_of("folded"), Some("true"));
            assert_eq!(row1.str_of("estimate"), Some("true"));
            assert_eq!(row1.str_of("usdMicros"), Some("250"), "banked the estimate as a placeholder");
        }
        fn fold_moves_spend_even_when_the_row_is_absent() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r = reserve(e.ctx(), &b, req("bob", 1, 250), WALL, 0, FOLD_AFTER).expect("admitted");
            // Delete the row to simulate a crash between the reserve CAS and the row
            // write — the accounting still lands, the ledger keeps a hole.
            e.object_delete("ws/b/ledger/1", &owner_p("alice"), crate::wasm_exec::CascadeMode::None, None)
                .expect("delete the row");
            let _ = r;
            reserve(e.ctx(), &b, req("carol", 0, 0), WALL, FOLD_AFTER, FOLD_AFTER).expect("admitted, folds seq 1");
            let end = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&end, "spentUsdMicros"), 250, "accounting lands even with the row absent");
        }
        /// a "crash between `release`'s two writes" —
        /// the row lands (`release_row`) but the totals compensation write
        /// (`release_reservation`) never runs (simulated here by calling the two
        /// halves directly and skipping the second, rather than through
        /// `release()`). The reservation stays open in `openReservations`, so it
        /// eventually ages into a LATER fold. Without the self-heal that fold would
        /// bank the reservation's stale ESTIMATE as spent — billing a call the
        /// row itself already recorded as free. The self-heal: `fold_expired`
        /// consults the row and, finding it already terminal, banks the row's
        /// own real figure (0) instead.
        fn a_crash_between_releases_two_writes_self_heals_at_the_next_fold_without_double_billing() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r = reserve(e.ctx(), &b, req("bob", 1, 500), WALL, 0, FOLD_AFTER).expect("admitted");
            let owner = owner_p("alice");

            // Simulate the crash: the row write lands, the totals compensation
            // write never runs.
            release_row(e.ctx(), &b, &owner, r.seq, 0, WALL).expect("row released");
            let row_after_release = e.object_get("ws/b/ledger/1", &owner_p("alice")).expect("row exists");
            assert_eq!(row_after_release.str_of("released"), Some("true"));
            let mid = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&mid, "reservedUsdMicros"), 500, "the totals write never ran — still shows open");

            // A later reserve, at/after the fold horizon, folds seq 1.
            reserve(e.ctx(), &b, req("carol", 0, 0), WALL, FOLD_AFTER, FOLD_AFTER).expect("folds seq 1");
            let end = read_totals(&e, "ws/b", "alice");
            assert_eq!(
                json_dec0(&end, "spentUsdMicros"),
                0,
                "a released call must never be billed, even via a self-heal"
            );
            assert_eq!(json_dec0(&end, "reservedUsdMicros"), 0);

            // The row itself is untouched by the fold — still exactly the
            // released row, never re-stamped `folded`.
            let row_final = e.object_get("ws/b/ledger/1", &owner_p("alice")).expect("row exists");
            assert_eq!(row_final, row_after_release, "the fold must never rewrite an already-terminal row");
            assert!(!row_final.contains_key("folded"), "a released row is never also stamped folded");
        }
        fn fold_leaves_a_young_reservation_untouched() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            reserve(e.ctx(), &b, req("bob", 1, 250), WALL, 0, FOLD_AFTER).expect("admitted");
            // A reserve just under the fold horizon must not fold it.
            reserve(e.ctx(), &b, req("carol", 0, 0), WALL, FOLD_AFTER - 1, FOLD_AFTER).expect("admitted, no fold");
            let end = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&end, "reservedUsdMicros"), 250, "young reservation still open");
            assert_eq!(json_dec0(&end, "spentUsdMicros"), 0);
        }
        crate::tests::test_support::run_cases!(
            fold_moves_spend_and_stamps_a_present_row,
            fold_moves_spend_even_when_the_row_is_absent,
            a_crash_between_releases_two_writes_self_heals_at_the_next_fold_without_double_billing,
            fold_leaves_a_young_reservation_untouched,
        );
    }

    #[test]
    fn reconcile_twice_cases() {
        /// A `reconcile` that ARRIVES A SECOND TIME after the row
        /// is gone — the row write failed, or was never attempted, or the row
        /// was pruned/deleted by something else — must be idempotent on the
        /// SAME totals-committed state a first reconcile with no row at all
        /// would see. `reconcile`'s absent-`openReservations` branch must not
        /// always apply the `actual − estimate` correction: that mistakes
        /// "the row happens to be gone" for "this was folded", so a second
        /// reconcile on an already-reconciled-but-rowless reservation would re-apply
        /// the correction and erase the first reconcile's own spend.
        fn reconcile_twice_after_the_row_is_gone_is_idempotent_on_totals() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r = reserve(e.ctx(), &b, req("bob", 1, 500), WALL, 0, FOLD_AFTER).expect("admitted");

            // The row's own write can never be observed to fail here (the owner
            // always owns a row it just birthed), so the row is deleted outright
            // to stand in for "the row is gone" by ANY means — the totals side
            // must not care why.
            e.object_delete("ws/b/ledger/1", &owner_p("alice"), crate::wasm_exec::CascadeMode::None, None)
                .expect("row deleted");

            // actual (200) != estimate (500) so a spurious second correction is
            // visible as a non-zero delta, not masked by a zero-magnitude one.
            let tier2 =
                ReconcileOutcome::Tier2 { input_tokens: 0, output_tokens: 0, cache_read_tokens: 0, usd_micros: 200 };
            reconcile(e.ctx(), &b, r.clone(), tier2.clone(), WALL, 0, FOLD_AFTER).expect("first reconcile");
            let after1 = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&after1, "spentUsdMicros"), 200, "P1: the first reconcile's own spend must land");
            assert_eq!(json_dec0(&after1, "reservedUsdMicros"), 0);

            // A second reconcile of the SAME reservation (a caller retry that
            // never saw the first call's own success) must be a total no-op —
            // never a second correction.
            reconcile(e.ctx(), &b, r, tier2, WALL, 0, FOLD_AFTER).expect("second reconcile, idempotent");
            let after2 = read_totals(&e, "ws/b", "alice");
            assert_eq!(
                json_dec0(&after2, "spentUsdMicros"),
                200,
                "P1: a second reconcile on an ABSENT row must still be a no-op on totals"
            );
            assert_eq!(json_dec0(&after2, "reservedUsdMicros"), 0);
        }
        /// Contention on the ledger is a capacity refusal with the same fallback as every other
        /// (retry later), so it answers the registered `unavailable`, not a code of its own. Spelled as
        /// a literal so the test does not move with the constant it replaces.
        fn reserve_refuses_unavailable_once_the_wall_budget_is_exhausted() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let err = reserve(e.ctx(), &b, req("bob", 0, 0), Duration::ZERO, 1_000, FOLD_AFTER)
                .expect_err("a zero wall budget can never win a compare-and-swap");
            assert_eq!(refused_code(&err), "unavailable");
            assert_ne!(refused_code(&err), "egress-busy", "the retired name must not come back");
        }
        /// The probabilistic half: under REAL sustained contention from many
        /// writers, `reserve` retries on every `412` rather than surfacing it
        /// directly — proven by these threads producing a positive `conflicts`
        /// count while `reserve` still eventually lands (this repo's per-object
        /// write lock is FAIR, not adversarial, so an unbounded wall budget always
        /// eventually wins; a starved-forever outcome needs the wall budget itself
        /// to run out, covered deterministically above).
        fn reserve_retries_through_real_contention_and_still_lands() {
            let e = Arc::new(exec());
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let conflicts = Arc::new(AtomicU64::new(0));
            let mut spammers = Vec::new();
            for _ in 0..8 {
                let e2 = e.clone();
                let stop2 = stop.clone();
                let c2 = conflicts.clone();
                spammers.push(std::thread::spawn(move || {
                    let p = owner_p("alice");
                    while !stop2.load(Ordering::Relaxed) {
                        // ADR-0148 D6: the attributes and the tag from ONE snapshot.
                        if let Some((attrs, etag)) =
                            e2.ctx().read_object_tagged_checked("ws/b/state", &p).ok().flatten()
                        {
                            let mut env = parse_totals(&attrs, "t").expect("totals parses");
                            let spent = json_dec0(&env, "spentUsdMicros");
                            set_dec(&mut env, "spentUsdMicros", spent + 1);
                            let mut incoming = BTreeMap::new();
                            incoming.insert(
                                "totals".to_string(),
                                serde_json::Value::from(serialize_totals(&env).expect("totals serializes")),
                            );
                            match e2.object_put(
                                "ws/b/state",
                                &p,
                                incoming,
                                Some(crate::Preconditions::if_match_value(&etag)),
                            ) {
                                Ok(_) => {}
                                Err(InvokeError::PreconditionFailed(_)) => {
                                    c2.fetch_add(1, Ordering::Relaxed);
                                }
                                Err(other) => panic!("unexpected error: {other:?}"),
                            }
                        }
                    }
                }));
            }
            std::thread::sleep(Duration::from_millis(20));
            let r = reserve(e.ctx(), &b, req("bob", 0, 0), Duration::from_secs(5), 1_000, FOLD_AFTER)
                .expect("an unbounded wall budget always eventually wins against a fair lock");
            stop.store(true, Ordering::Relaxed);
            for s in spammers {
                s.join().unwrap();
            }
            assert_eq!(r.seq, 1);
            assert!(conflicts.load(Ordering::Relaxed) > 0, "the race actually produced contention (412s observed)");
        }
        fn a_ledger_the_owner_cannot_write_releases_the_reservation_and_refuses_ungoverned() {
            let mut e = exec();
            // The ledger prefix is itself a marked anchor whose write policy
            // excludes the budget's own owner.
            let admin = owner_p("root");
            e.set_policy_inheritance(true);
            let ledger_anchor_policy =
                json!({"read": ["public"], "write": ["role:nope"], "delete": ["role:nope"], "inherit": true});
            let mut anchor_attrs = BTreeMap::new();
            anchor_attrs.insert("$policy".to_string(), serde_json::Value::from(ledger_anchor_policy.to_string()));
            e.object_put("ws/b/ledger", &admin, anchor_attrs, None).expect("seed ledger anchor");

            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            e.set_governed_creation(true);

            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let before = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&before, "nextLedgerSeq"), 1);

            let err =
                reserve(e.ctx(), &b, req("bob", 1, 500), WALL, 1_000, FOLD_AFTER).expect_err("ledger refuses the row");
            assert_eq!(refused_code(&err), BUDGET_UNGOVERNED);

            let after = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&after, "reservedUsdMicros"), 0, "released");
            assert_eq!(json_dec0(&after, "calls"), 0, "released");
            // `nextLedgerSeq` is NOT rolled back — the sequence is consumed.
            assert_eq!(json_dec0(&after, "nextLedgerSeq"), 2);
            let open = after.get("openReservations").and_then(Value::as_object);
            assert!(open.map(|o| o.is_empty()).unwrap_or(true));
        }
        crate::tests::test_support::run_cases!(
            reconcile_twice_after_the_row_is_gone_is_idempotent_on_totals,
            reserve_refuses_unavailable_once_the_wall_budget_is_exhausted,
            reserve_retries_through_real_contention_and_still_lands,
            a_ledger_the_owner_cannot_write_releases_the_reservation_and_refuses_ungoverned,
        );
    }

    // ---- release/reconcile ordering and idempotency --

    /// Gives the executor the creation list read from `value`.
    fn allow(exec: &mut WasmtimeExecutor, value: &str) {
        exec.set_creation_allow(crate::policy::allow_list_or_nobody("RESTACT_CREATION_ALLOW", Some(value.as_ref())));
    }

    /// The host's usage row is not a creation `RESTACT_CREATION_ALLOW` is asked about.
    #[test]
    fn a_usage_row_is_written_under_a_creation_list_naming_nobody_on_it() {
        let mut e = exec();
        seed_state(
            &e,
            "ws/b",
            "alice",
            BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
        );
        allow(&mut e, "sub:somebody");
        let attrs = BTreeMap::from([("k".to_string(), serde_json::Value::from("v"))]);
        e.object_put("free/x", &owner_p("alice"), attrs, None).expect_err("control: the list is in force");
        let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
        reserve(e.ctx(), &b, req("bob", 1, 500), WALL, 1_000, FOLD_AFTER).expect("admitted");
        assert!(e.ctx().object_owner("ws/b/ledger/1").unwrap().is_some(), "the row was written");
    }

    #[test]
    fn release_row_first_cases() {
        /// [`release`]'s row-FIRST order, pinned by making `release_row`'s
        /// own write genuinely fail (a row governed by someone else's `$policy`,
        /// not the budget owner) while `release_reservation`'s totals write would
        /// otherwise succeed cleanly. `totals` and the row are seeded directly —
        /// standing in for a reservation `reserve` already admitted — since a
        /// row already misgoverned this way can never be BORN by `reserve`
        /// itself (that is `a_ledger_the_owner_cannot_write_…`, a different
        /// scenario: refusal at birth, not at release). Under row-first the `?`
        /// after `release_row` returns before `release_reservation` ever runs,
        /// so `reservedUsdMicros` stays exactly 500; under totals-first it would
        /// already read 0 by the time the row's failure is discovered.
        fn release_row_first_a_governed_row_leaves_totals_untouched_when_the_row_write_fails() {
            let e = exec();
            let eve = owner_p("eve");
            let mut row_attrs = BTreeMap::new();
            row_attrs.insert(
                "$policy".to_string(),
                serde_json::Value::from(
                    json!({"read": ["public"], "write": ["role:nope"], "delete": ["role:nope"], "inherit": false})
                        .to_string(),
                ),
            );
            row_attrs.insert("kind".to_string(), serde_json::Value::from("verb-llm".to_string()));
            row_attrs.insert("principal".to_string(), serde_json::Value::from("bob".to_string()));
            row_attrs.insert("calls".to_string(), serde_json::Value::from("1".to_string()));
            row_attrs.insert("usdMicros".to_string(), serde_json::Value::from("500".to_string()));
            row_attrs.insert("estimate".to_string(), serde_json::Value::from("true".to_string()));
            row_attrs.insert("cacheState".to_string(), serde_json::Value::from("unknown".to_string()));
            row_attrs.insert("reservedAt".to_string(), serde_json::Value::from("0".to_string()));
            e.object_put("ws/b/ledger/1", &eve, row_attrs, None).expect("seed a row the budget owner cannot write");

            let mut totals = base_totals(0);
            totals["reservedUsdMicros"] = Value::String("500".to_string());
            totals["calls"] = Value::String("1".to_string());
            totals["bySubject"] = json!({"bob": {"reservedUsdMicros": "500", "calls": "1"}});
            totals["nextLedgerSeq"] = Value::String("2".to_string());
            totals["openReservations"] = json!({"1": {"principal": "bob", "usdMicros": "500", "reservedAt": "0"}});
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals.to_string()))]),
            );

            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r = Reservation { seq: 1, estimate_usd_micros: 500, principal: "bob".to_string() };
            release(e.ctx(), &b, &r, WALL, 0, FOLD_AFTER)
                .expect_err("the row write is refused — release() must surface it");

            let after = read_totals(&e, "ws/b", "alice");
            assert_eq!(
                json_dec0(&after, "reservedUsdMicros"),
                500,
                "row-first: release_row's refusal must return before release_reservation ever touches totals"
            );
        }
        /// [`reconcile`]'s totals-FIRST order — the opposite of
        /// [`release`]'s row-first order above, and deliberately so (the ruling
        /// clause). Same construction (a row governed by someone else's
        /// `$policy`, seeded directly alongside totals standing in for an
        /// already-admitted reservation), but the assertion is the MIRROR of the
        /// row-first test's: under totals-first, `reconcile_totals`'s CAS has
        /// already landed (`reservedUsdMicros` -> 0, `spentUsdMicros` -> the
        /// actual) by the time `update_row`'s write is discovered to be refused,
        /// so totals show the settlement even though `reconcile()` still
        /// surfaces the row's `Err`. Under a (wrong) row-first reconcile, the
        /// row's `?` would return before `reconcile_totals` ever ran, and totals
        /// would stay at the pre-reconcile figures — this is exactly what a
        /// reverted totals-first-to-row-first mutation flips, and this test
        /// catches it (unlike `reconcile_crash_between_totals_and_the_row_…`
        /// below, whose two idempotent no-op arms mask an ordering swap).
        fn reconcile_totals_first_a_governed_row_leaves_totals_updated_even_when_the_row_write_fails() {
            let e = exec();
            let eve = owner_p("eve");
            let mut row_attrs = BTreeMap::new();
            row_attrs.insert(
                "$policy".to_string(),
                serde_json::Value::from(
                    json!({"read": ["public"], "write": ["role:nope"], "delete": ["role:nope"], "inherit": false})
                        .to_string(),
                ),
            );
            row_attrs.insert("kind".to_string(), serde_json::Value::from("verb-llm".to_string()));
            row_attrs.insert("principal".to_string(), serde_json::Value::from("bob".to_string()));
            row_attrs.insert("calls".to_string(), serde_json::Value::from("1".to_string()));
            row_attrs.insert("usdMicros".to_string(), serde_json::Value::from("500".to_string()));
            row_attrs.insert("estimate".to_string(), serde_json::Value::from("true".to_string()));
            row_attrs.insert("cacheState".to_string(), serde_json::Value::from("unknown".to_string()));
            row_attrs.insert("reservedAt".to_string(), serde_json::Value::from("0".to_string()));
            e.object_put("ws/b/ledger/1", &eve, row_attrs, None).expect("seed a row the budget owner cannot write");

            let mut totals = base_totals(0);
            totals["reservedUsdMicros"] = Value::String("500".to_string());
            totals["calls"] = Value::String("1".to_string());
            totals["bySubject"] = json!({"bob": {"reservedUsdMicros": "500", "calls": "1"}});
            totals["nextLedgerSeq"] = Value::String("2".to_string());
            totals["openReservations"] = json!({"1": {"principal": "bob", "usdMicros": "500", "reservedAt": "0"}});
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals.to_string()))]),
            );

            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r = Reservation { seq: 1, estimate_usd_micros: 500, principal: "bob".to_string() };
            reconcile(e.ctx(), &b, r, ReconcileOutcome::Tier1, WALL, 0, FOLD_AFTER)
                .expect_err("the row write is refused — reconcile() must surface it");

            let after = read_totals(&e, "ws/b", "alice");
            assert_eq!(
                json_dec0(&after, "reservedUsdMicros"),
                0,
                "totals-first: reconcile_totals already landed before the row's refusal surfaced"
            );
            assert_eq!(
                json_dec0(&after, "spentUsdMicros"),
                500,
                "totals-first: the actual was already banked before the row's refusal surfaced"
            );
        }
        /// Releasing the SAME reservation twice must never eat an UNRELATED live
        /// reservation's headroom. This is the only test that exercises
        /// `release_reservation`'s `still_open` guard (arm 1's own condition).
        fn release_twice_does_not_eat_an_unrelated_live_reservations_headroom() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r1 = reserve(e.ctx(), &b, req("bob", 1, 500), WALL, 0, FOLD_AFTER).expect("admitted");
            let _r2 = reserve(e.ctx(), &b, req("carol", 1, 300), WALL, 0, FOLD_AFTER).expect("admitted");

            release(e.ctx(), &b, &r1, WALL, 0, FOLD_AFTER).expect("first release");
            let after1 = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&after1, "reservedUsdMicros"), 300, "only bob's reservation is released");

            release(e.ctx(), &b, &r1, WALL, 0, FOLD_AFTER).expect("second release, idempotent");
            let after2 = read_totals(&e, "ws/b", "alice");
            assert_eq!(
                json_dec0(&after2, "reservedUsdMicros"),
                300,
                "n-3 (P2): a second release must never eat an unrelated live reservation's headroom"
            );
        }
        /// The release-after-fold probe: a reservation whose row hasn't gone
        /// terminal ages into a fold (banking its estimate as a PLACEHOLDER
        /// spend, D6 step 4), and only THEN is `release`d — the call never
        /// actually happened. Arm 2 (folded) must reverse that placeholder spend
        /// back out, leaving `reservedUsdMicros` at 0 (already resolved by the
        /// fold) and `spentUsdMicros` back to its pre-fold value.
        fn release_after_fold_reverses_the_banked_estimate_back_out() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r = reserve(e.ctx(), &b, req("bob", 1, 500), WALL, 0, FOLD_AFTER).expect("admitted");

            // A later reserve, at/after the fold horizon, folds seq 1 — its row
            // is still non-terminal, so the estimate is banked as spent.
            reserve(e.ctx(), &b, req("carol", 0, 0), WALL, FOLD_AFTER, FOLD_AFTER).expect("folds seq 1");
            let mid = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&mid, "reservedUsdMicros"), 0, "fold already reclaimed the reservation");
            assert_eq!(json_dec0(&mid, "spentUsdMicros"), 500, "fold banked the estimate as a placeholder spend");

            release(e.ctx(), &b, &r, WALL, FOLD_AFTER, FOLD_AFTER).expect("release, arm 2 (folded)");
            let end = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&end, "reservedUsdMicros"), 0, "still zero — the fold already resolved it");
            assert_eq!(
                json_dec0(&end, "spentUsdMicros"),
                0,
                "the call never happened — the placeholder spend must come back out, back to pre-fold"
            );
        }
        crate::tests::test_support::run_cases!(
            release_row_first_a_governed_row_leaves_totals_untouched_when_the_row_write_fails,
            reconcile_totals_first_a_governed_row_leaves_totals_updated_even_when_the_row_write_fails,
            release_twice_does_not_eat_an_unrelated_live_reservations_headroom,
            release_after_fold_reverses_the_banked_estimate_back_out,
        );
    }

    // ---- concurrency: the host's `object_put`+If-Match vs an embedder's own --
    // ---- writer -- both funnel through the same per-object write lock --------

    /// Spawn `RESERVE_ROUNDS` host-reserve threads racing `WRITER_ROUNDS`
    /// embedder-writer threads (parameterized by `embedder_write`, either an
    /// `If-Match` `PUT` (a1) or a verb-tier `set-at-if` (a2)) against the same
    /// `<b>/state`. Both writer kinds bump `spentUsdMicros` by
    /// `EMBEDDER_DELTA` on each of their successful writes. Asserts zero lost
    /// updates on EITHER side and that the race actually produced `412`s
    /// (real contention, not just serialized no-ops).
    ///
    /// I4: the review traced one observed
    /// `concurrency_a2` flake (~1/45 runs at load ≈ 14–17) to 12
    /// embedder-writer threads BUSY-SPINNING (no yield, no backoff) against
    /// 12 host-reserve threads each given only a 5s wall budget, on a
    /// 4-physical-core box — a starvation race the reserve side could lose.
    /// The fix: ≤ 4 writer threads, a `yield_now()` between retries (no
    /// busy-spin), and a 60s reserve wall budget. That fix alone still left
    /// this repro RED at real load (7 of 20 runs failed the "at least one
    /// real 412" assertion — retries observed: 0): `std::thread::spawn`
    /// returns as soon as the OS accepts the thread, not once it actually
    /// runs, so on a loaded box the reserve threads could finish their
    /// entire read-compute-CAS before the last writer thread was even
    /// scheduled once, collapsing the race to serialized, non-overlapping
    /// writes. A `Barrier` gating every racing thread's FIRST write attempt
    /// on every other racing thread reaching that same point removes the
    /// spawn-order staggering and makes the first round genuinely
    /// concurrent, so contention is structural, not hoped for.
    const EMBEDDER_DELTA: u128 = 7;
    const RESERVE_ROUNDS: u64 = 12;
    const WRITER_ROUNDS: u64 = 4;
    const RESERVE_WALL_BUDGET: Duration = Duration::from_secs(60);

    fn run_concurrency_pair(embedder_write: fn(&WasmtimeExecutor, &Principal, u128) -> Result<(), InvokeError>) {
        let e = Arc::new(exec());
        seed_state(
            &e,
            "ws/b",
            "alice",
            BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
        );
        let b = Arc::new(resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves"));
        // I4: instrumented so the assertion below PROVES contention occurred
        // rather than merely being consistent with it.
        let observed_precondition_failed_retries = Arc::new(AtomicU64::new(0));
        // I4 (fix round 1): `std::thread::spawn` returns as soon as the OS
        // has accepted the thread, not once it is actually scheduled and
        // running -- on a loaded box the RESERVE_ROUNDS threads can each
        // read-compute-CAS and finish before the last WRITER_ROUNDS thread
        // is even scheduled for the first time, so the race collapses to
        // serialized, non-overlapping writes and `retries` observes 0. A
        // `Barrier` released only once every racing thread has reached its
        // first write attempt removes that spawn-order staggering and makes
        // the first round of writes genuinely concurrent, so contention is
        // no longer a matter of luck.
        let start = Arc::new(Barrier::new((RESERVE_ROUNDS + WRITER_ROUNDS) as usize));

        let mut reserve_handles = Vec::new();
        for i in 0..RESERVE_ROUNDS {
            let e2 = e.clone();
            let b2 = b.clone();
            let start2 = start.clone();
            reserve_handles.push(std::thread::spawn(move || {
                start2.wait();
                reserve(e2.ctx(), &b2, req("bob", 0, 0), RESERVE_WALL_BUDGET, 1_000 + u128::from(i), FOLD_AFTER)
                    // I4(a): name the real cause on failure rather than a
                    // generic `.expect(...)` message.
                    .unwrap_or_else(|e| panic!("host reserve failed: {e:?}"))
            }));
        }
        let mut writer_handles = Vec::new();
        for _ in 0..WRITER_ROUNDS {
            let e2 = e.clone();
            let c2 = observed_precondition_failed_retries.clone();
            let start2 = start.clone();
            writer_handles.push(std::thread::spawn(move || {
                let p = owner_p("alice");
                start2.wait();
                loop {
                    match embedder_write(&e2, &p, EMBEDDER_DELTA) {
                        Ok(()) => break,
                        Err(InvokeError::PreconditionFailed(_)) => {
                            c2.fetch_add(1, Ordering::Relaxed);
                            // I4(b): yield between retries — no busy-spin.
                            std::thread::yield_now();
                            continue;
                        }
                        Err(other) => panic!("unexpected error: {other:?}"),
                    }
                }
            }));
        }
        for h in reserve_handles {
            h.join().unwrap();
        }
        for h in writer_handles {
            h.join().unwrap();
        }

        let end = read_totals(&e, "ws/b", "alice");
        assert_eq!(json_dec0(&end, "calls"), RESERVE_ROUNDS as u128, "every host reserve landed, zero lost updates");
        assert_eq!(
            json_dec0(&end, "spentUsdMicros"),
            EMBEDDER_DELTA * WRITER_ROUNDS as u128,
            "every embedder write landed, zero lost updates"
        );
        let retries = observed_precondition_failed_retries.load(Ordering::Relaxed);
        assert!(
            retries >= 1,
            "the race must produce at least one real 412 (contention proven, not hoped for): {retries}"
        );
    }

    /// a1: an embedder's data-plane `If-Match` `PUT` — `object_put` with the
    /// current representation's ETag, the same primitive an HTTP
    /// `PUT /act/ws/b/state` with an `If-Match` header drives.
    fn if_match_write(exec: &WasmtimeExecutor, p: &Principal, delta: u128) -> Result<(), InvokeError> {
        // ADR-0148 D6: the attributes and the tag from ONE snapshot.
        let (attrs, etag) =
            exec.ctx().read_object_tagged_checked("ws/b/state", p).expect("no fault").expect("state readable");
        let mut env = parse_totals(&attrs, "t").expect("totals parses");
        let spent = json_dec0(&env, "spentUsdMicros");
        set_dec(&mut env, "spentUsdMicros", spent + delta);
        let mut incoming = BTreeMap::new();
        incoming.insert("totals".to_string(), serde_json::Value::from(serialize_totals(&env)?));
        // I4 (fix round 1): widen the read-to-write window with a short
        // sleep so this simulated embedder's read/compute/write cycle
        // overlaps the other 15 racing threads' attempts on real wall-clock
        // time regardless of how many cores the scheduler actually grants
        // this process at any instant -- a bare read+write pair can complete
        // in nanoseconds and never truly interleave with anything even when
        // every thread is released at once (see `run_concurrency_pair`'s
        // `Barrier`), which is what produced the observed 0-retry flakes.
        // A real embedder's round trip (JS engine, network) is never this
        // fast, so this also better models what it stands in for.
        std::thread::sleep(Duration::from_millis(2));
        exec.object_put("ws/b/state", p, incoming, Some(crate::Preconditions::if_match_value(&etag))).map(|_| ())
    }

    /// a2: the consumer's exact shape — a verb-tier `set-at-if` retry loop over
    /// the single `totals` property: read the property's current value, compute
    /// the new one, `set-at-if(prev, next)`, retry on `precondition-failed`.
    fn set_at_if_write(exec: &WasmtimeExecutor, p: &Principal, delta: u128) -> Result<(), InvokeError> {
        let attrs = exec.object_get("ws/b/state", p).expect("state readable");
        let prev_raw = attrs.str_of("totals").map(String::from).expect("totals present");
        let mut env = parse_totals(&attrs, "t").expect("totals parses");
        let spent = json_dec0(&env, "spentUsdMicros");
        set_dec(&mut env, "spentUsdMicros", spent + delta);
        let next_raw = serialize_totals(&env)?;
        // I4 (fix round 1): see `if_match_write`'s comment -- same widened
        // read-to-write window, same reason.
        std::thread::sleep(Duration::from_millis(2));
        exec.object_set_at_if("ws/b/state", "totals", next_raw.into(), Some(prev_raw.into()), p)
    }

    #[test]
    fn reconcile_crash_between_totals_cases() {
        /// [`reconcile`]'s own ordering — totals land, THEN the
        /// row — pinned the same way the fold self-heal test pins `release`'s
        /// order: simulate the crash by calling [`reconcile_totals`] directly
        /// (skipping [`update_row`] entirely), then retry through the REAL
        /// `reconcile()`. (a) totals are already resolved after the simulated
        /// crash; (b) the retry is a no-op on totals and still completes the row.
        fn reconcile_crash_between_totals_and_the_row_then_a_retry_completes_the_row() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r = reserve(e.ctx(), &b, req("bob", 1, 500), WALL, 0, FOLD_AFTER).expect("admitted");
            let owner = owner_p("alice");

            // Simulate the crash: land the totals half directly, never call
            // `update_row` — `reconcile()`'s own second step never runs.
            reconcile_totals(e.ctx(), &b, &owner, &r, 200, WALL, 0, FOLD_AFTER).expect("totals landed");
            let mid = read_totals(&e, "ws/b", "alice");
            assert_eq!(
                json_dec0(&mid, "spentUsdMicros"),
                200,
                "(a) totals are already resolved after the simulated crash"
            );
            assert_eq!(json_dec0(&mid, "reservedUsdMicros"), 0);
            let row_mid = e.object_get("ws/b/ledger/1", &owner_p("alice")).expect("row exists");
            assert!(!row_mid.contains_key("reconciledAt"), "the row was never touched by the simulated crash");

            // A retry — the caller never saw the first call's own success —
            // through the REAL `reconcile()`.
            let tier2 =
                ReconcileOutcome::Tier2 { input_tokens: 0, output_tokens: 0, cache_read_tokens: 0, usd_micros: 200 };
            reconcile(e.ctx(), &b, r, tier2, WALL, 1, FOLD_AFTER).expect("retry completes");
            let end = read_totals(&e, "ws/b", "alice");
            assert_eq!(end, mid, "(b) the retry is a no-op on totals");
            let row_end = e.object_get("ws/b/ledger/1", &owner_p("alice")).expect("row exists");
            assert!(row_end.contains_key("reconciledAt"), "(b) the retry still completes the row");
            assert_eq!(row_end.str_of("usdMicros"), Some("200"));
        }
        fn unknown_members_survive_reserve_and_reconcile_and_fold_and_rollover() {
            let e = exec();
            let mut totals = base_totals(0);
            totals["x"] = Value::String("1".to_string());
            totals["bySubject"] = json!({"alice_sub": {"y": "kept", "spentUsdMicros": "0"}});
            totals["periodStart"] = Value::String("0".to_string());
            let mut attrs = BTreeMap::new();
            attrs.insert("totals".to_string(), serde_json::Value::from(totals.to_string()));
            attrs.insert("periodSeconds".to_string(), serde_json::Value::from("10".to_string()));
            attrs.insert("principal".to_string(), serde_json::Value::from("an-owner-convention-field".to_string()));
            seed_state(&e, "ws/b", "alice", attrs);
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");

            let r = reserve(e.ctx(), &b, req("alice_sub", 1, 10), WALL, 5_000, FOLD_AFTER).expect("admitted");
            // Force a rollover on this same call too (periodSeconds=10 -> 10_000ms;
            // now=5000 doesn't roll yet, so reconcile at a later "now" to exercise a
            // second reserve past the boundary instead).
            reconcile(e.ctx(), &b, r, ReconcileOutcome::Tier1, WALL, 6_000, FOLD_AFTER).expect("reconciles");

            // A later reserve well past the period boundary triggers rollover too.
            let r2 =
                reserve(e.ctx(), &b, req("alice_sub", 0, 0), WALL, 50_000, FOLD_AFTER).expect("admitted, rolls over");
            reconcile(e.ctx(), &b, r2, ReconcileOutcome::Tier0, WALL, 50_100, FOLD_AFTER).expect("reconciles");

            let end = read_totals(&e, "ws/b", "alice");
            assert_eq!(end.get("x"), Some(&Value::String("1".to_string())), "foreign top-level totals member kept");
            let by_subject = end.get("bySubject").unwrap().as_object().unwrap();
            let alice_sub = by_subject.get("alice_sub").unwrap().as_object().unwrap();
            assert_eq!(alice_sub.get("y"), Some(&Value::String("kept".to_string())), "foreign bySubject.<x>.y kept");

            // Enumeration (item d): every top-level member OTHER than `totals` is
            // byte-identical to the seed.
            let final_attrs = e.object_get("ws/b/state", &owner_p("alice")).expect("state readable");
            assert_eq!(final_attrs.str_of("periodSeconds"), Some("10"));
            assert_eq!(final_attrs.str_of("principal"), Some("an-owner-convention-field"));
        }
        fn concurrency_a1_host_reserve_races_an_if_match_embedder_writer() {
            run_concurrency_pair(if_match_write);
        }
        fn concurrency_a2_host_reserve_races_a_verb_tier_set_at_if_writer() {
            run_concurrency_pair(set_at_if_write);
        }
        crate::tests::test_support::run_cases!(
            reconcile_crash_between_totals_and_the_row_then_a_retry_completes_the_row,
            unknown_members_survive_reserve_and_reconcile_and_fold_and_rollover,
            concurrency_a1_host_reserve_races_an_if_match_embedder_writer,
            concurrency_a2_host_reserve_races_a_verb_tier_set_at_if_writer,
        );
    }
    // ======================================================================
    // Fix round 4 — new pinning tests (r-1/r-2 probes, r-3/r-4
    // mutation-pinning) plus the STRUCTURAL sequence-property test.
    // ======================================================================

    #[test]
    fn release_retry_cases() {
        /// After a release whose row write
        /// landed but totals compensation was lost to a concurrent fold (the
        /// fold self-heals by consulting the now-terminal row, banking `0`, not
        /// the held `500`), a caller's retry of the SAME release must be a pure
        /// no-op — an UNRELATED prior spend survives untouched. A fold that recorded ONLY `estimate` (no separate
        /// `banked`) would have `release`'s arm-2 correction subtract the held `500` a SECOND time, landing at `500`
        /// instead of `1000`.
        fn release_retry_after_a_release_crash_and_fold_leaves_unrelated_spend_intact_pr1() {
            let e = exec();
            let mut totals = base_totals(0);
            totals["spentUsdMicros"] = Value::String("1000".to_string());
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&totals)))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let owner = owner_p("alice");
            let r = reserve(e.ctx(), &b, req("bob", 1, 500), WALL, 0, FOLD_AFTER).expect("admitted");
            release_row(e.ctx(), &b, &owner, r.seq, 0, WALL)
                .expect("row released (totals half lost to the simulated crash)");
            reserve(e.ctx(), &b, req("carol", 0, 0), WALL, FOLD_AFTER, FOLD_AFTER)
                .expect("folds seq 1, self-heals against the terminal row");
            let mid = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&mid, "spentUsdMicros"), 1000, "the fold's self-heal must bank 0, not the held 500");
            release(e.ctx(), &b, &r, WALL, FOLD_AFTER, FOLD_AFTER).expect("release retry");
            let end = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&end, "spentUsdMicros"), 1000, "PR1: unrelated spend must survive intact");
        }
        /// The same crash+fold as the release-retry case above, but a reconcile arrives instead of a
        /// release retry. The upfront terminal-row precheck (the row is
        /// already `released`) makes this a TRUE no-op before any totals CAS,
        /// so it lands at `1000`; the fold's own self-heal alone would
        /// leave the reconcile free to correct the totals again. Without the upfront check, the reconcile would run its arm-2
        /// correction against the held estimate, billing `actual − estimate = 200 − 500`, saturating to land at `700`.
        fn reconcile_after_a_release_crash_and_fold_is_a_true_no_op_pr2() {
            let e = exec();
            let mut totals = base_totals(0);
            totals["spentUsdMicros"] = Value::String("1000".to_string());
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&totals)))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let owner = owner_p("alice");
            let r = reserve(e.ctx(), &b, req("bob", 1, 500), WALL, 0, FOLD_AFTER).expect("admitted");
            release_row(e.ctx(), &b, &owner, r.seq, 0, WALL).expect("row released");
            reserve(e.ctx(), &b, req("carol", 0, 0), WALL, FOLD_AFTER, FOLD_AFTER).expect("folds seq 1, self-heals");
            let mid = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&mid, "spentUsdMicros"), 1000);
            let tier2 =
                ReconcileOutcome::Tier2 { input_tokens: 0, output_tokens: 0, cache_read_tokens: 0, usd_micros: 200 };
            reconcile(e.ctx(), &b, r, tier2, WALL, FOLD_AFTER + 10, FOLD_AFTER)
                .expect("reconcile, intercepted by r-2's upfront check");
            let end = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&end, "spentUsdMicros"), 1000, "PR2 (combined r-1+r-2): must be a true no-op");
        }
        /// A released row — no fold ever involved — must never be
        /// billed by a later reconcile. Without the upfront check, the reconcile would find `openReservations[seq]` STILL
        /// present (the row-first release write landed but the row's own totals compensation never ran, simulating that
        /// exact crash) and bill the full `200` in arm 1 against a call the row already says never happened.
        fn a_released_row_is_never_billed_by_a_later_reconcile_pr8() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let owner = owner_p("alice");
            let r = reserve(e.ctx(), &b, req("bob", 1, 500), WALL, 0, FOLD_AFTER).expect("admitted");
            release_row(e.ctx(), &b, &owner, r.seq, 0, WALL)
                .expect("row released, totals compensation never ran (simulated crash)");
            let mid = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&mid, "reservedUsdMicros"), 500, "openReservations[seq] is still present");
            let tier2 =
                ReconcileOutcome::Tier2 { input_tokens: 0, output_tokens: 0, cache_read_tokens: 0, usd_micros: 200 };
            reconcile(e.ctx(), &b, r, tier2, WALL, 1, FOLD_AFTER)
                .expect("reconcile, intercepted by r-2's upfront check");
            let end = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&end, "spentUsdMicros"), 0, "PR8: a released row is never billed");
            assert_eq!(json_dec0(&end, "reservedUsdMicros"), 500, "totals are untouched by the no-op reconcile");
        }
        /// The mirror of the reconcile-after-release cases above:
        /// release-after-reconcile, no fold involved. A full `reconcile()`
        /// already consumed `openReservations[seq]` (arm 1: `reserved -= 500`,
        /// `spent += 200`) and marked the row `Terminal(200)`; a `release()`
        /// arriving afterward finds neither `openReservations` nor
        /// `foldedReservations` still carrying this seq (release_reservation's
        /// arm 3, decided from totals alone, never the row) and its row-half is
        /// separately a no-op on an already-terminal row — so `spentUsdMicros`
        /// and `calls` must be byte-identical before and after. `reserved-after-
        /// reconcile is unpinned` per the finding — this pins it.
        fn release_after_a_full_reconcile_is_a_true_no_op_pr4a() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r = reserve(e.ctx(), &b, req("bob", 1, 500), WALL, 0, FOLD_AFTER).expect("admitted");
            let tier2 =
                ReconcileOutcome::Tier2 { input_tokens: 0, output_tokens: 0, cache_read_tokens: 0, usd_micros: 200 };
            reconcile(e.ctx(), &b, r.clone(), tier2, WALL, 1, FOLD_AFTER).expect("full reconcile");
            let mid = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&mid, "spentUsdMicros"), 200, "arm 1 banked the actual");
            assert_eq!(json_dec0(&mid, "reservedUsdMicros"), 0, "arm 1 released the estimate");
            assert_eq!(json_dec0(&mid, "calls"), 1);
            release(e.ctx(), &b, &r, WALL, 2, FOLD_AFTER)
                .expect("release, arm 3 (neither open nor folded) — a true no-op");
            let end = read_totals(&e, "ws/b", "alice");
            assert_eq!(
                json_dec0(&end, "spentUsdMicros"),
                200,
                "PR4a: release-after-reconcile never touches spentUsdMicros"
            );
            assert_eq!(json_dec0(&end, "reservedUsdMicros"), 0);
            assert_eq!(
                json_dec0(&end, "calls"),
                1,
                "PR4a: release-after-reconcile never decrements calls a second time"
            );
        }
        crate::tests::test_support::run_cases!(
            release_retry_after_a_release_crash_and_fold_leaves_unrelated_spend_intact_pr1,
            reconcile_after_a_release_crash_and_fold_is_a_true_no_op_pr2,
            a_released_row_is_never_billed_by_a_later_reconcile_pr8,
            release_after_a_full_reconcile_is_a_true_no_op_pr4a,
        );
    }

    #[test]
    fn release_after_a_reconcile_cases() {
        /// Release-after-reconcile AFTER a
        /// fold banked the estimate first — a fold banks 500 as a placeholder
        /// spend, the reconcile's arm 2 corrects it to the real 200
        /// (`spent -= (banked − actual)` since `actual < banked`) and consumes
        /// `foldedReservations[seq]`, then a `release()` arriving afterward
        /// finds neither map still carrying this seq — the same true no-op as
        /// release-after-reconcile with no fold, reached via the fold path instead of the direct-reconcile one.
        fn release_after_a_reconcile_that_followed_a_fold_is_a_true_no_op_pr4b() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r = reserve(e.ctx(), &b, req("bob", 1, 500), WALL, 0, FOLD_AFTER).expect("admitted");
            reserve(e.ctx(), &b, req("carol", 0, 0), WALL, FOLD_AFTER, FOLD_AFTER)
                .expect("folds seq 1: banks the 500 estimate as a placeholder spend");
            let mid = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&mid, "spentUsdMicros"), 500, "fold banked the estimate");
            assert_eq!(json_dec0(&mid, "reservedUsdMicros"), 0);
            assert_eq!(
                json_dec0(&mid, "calls"),
                2,
                "fold never touches calls (r-5) — bob's original reserve (1) plus carol's own \
                 fold-triggering reserve (1), neither released or reconciled away yet"
            );
            let tier2 =
                ReconcileOutcome::Tier2 { input_tokens: 0, output_tokens: 0, cache_read_tokens: 0, usd_micros: 200 };
            reconcile(e.ctx(), &b, r.clone(), tier2, WALL, FOLD_AFTER + 10, FOLD_AFTER)
                .expect("arm 2: corrects the banked 500 down to the real 200");
            let after_reconcile = read_totals(&e, "ws/b", "alice");
            assert_eq!(
                json_dec0(&after_reconcile, "spentUsdMicros"),
                200,
                "arm 2 corrected the placeholder down to the real actual"
            );
            release(e.ctx(), &b, &r, WALL, FOLD_AFTER + 11, FOLD_AFTER)
                .expect("release, arm 3 (folded entry already consumed) — a true no-op");
            let end = read_totals(&e, "ws/b", "alice");
            assert_eq!(
                json_dec0(&end, "spentUsdMicros"),
                200,
                "PR4b: release-after-reconcile-after-fold never touches spentUsdMicros again"
            );
            assert_eq!(json_dec0(&end, "reservedUsdMicros"), 0);
            assert_eq!(
                json_dec0(&end, "calls"),
                2,
                "PR4b: release-after-reconcile-after-fold never decrements calls a second time \
                 (bob's own release is arm 3's no-op; carol's fold-triggering reserve is still live)"
            );
        }
        /// Pins arm-2 entry consumption for reconcile with a NONZERO
        /// correction (held=500, settled=200 — asymmetric, so a re-applied
        /// correction is visible). White-box (direct `reconcile_totals` calls,
        /// bypassing `update_row`'s row-terminal precheck) because the
        /// public `reconcile()` API's SECOND call would be intercepted by that
        /// upfront check before ever reaching arm 3 — this test exists to
        /// pin `reconcile_totals`'s OWN arm-2-then-arm-3 transition,
        /// independent of that precheck. Deleting
        /// `reconcile_totals`'s `folded_map.remove()` must make the second
        /// call re-apply the correction and this test die.
        fn reconcile_totals_consumes_its_folded_entry_after_a_fold_with_a_nonzero_delta_r3() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let owner = owner_p("alice");
            let r = reserve(e.ctx(), &b, req("bob", 1, 500), WALL, 0, FOLD_AFTER).expect("admitted");
            reserve(e.ctx(), &b, req("carol", 0, 0), WALL, FOLD_AFTER, FOLD_AFTER)
                .expect("folds seq 1, banks the 500 estimate");
            let mid = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&mid, "spentUsdMicros"), 500);

            // Arm 2: the real settled figure (200) corrects the placeholder (500) down.
            reconcile_totals(e.ctx(), &b, &owner, &r, 200, WALL, FOLD_AFTER + 10, FOLD_AFTER).expect("arm 2");
            let after_first = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&after_first, "spentUsdMicros"), 200, "arm 2 corrected 500 -> 200");
            let folded_after_first = get_obj(&after_first, "foldedReservations");
            assert!(!folded_after_first.contains_key("1"), "arm 2 must consume the entry");

            // Arm 3: the SAME reconcile arriving again finds neither map — a no-op.
            reconcile_totals(e.ctx(), &b, &owner, &r, 200, WALL, FOLD_AFTER + 20, FOLD_AFTER).expect("arm 3");
            let after_second = read_totals(&e, "ws/b", "alice");
            assert_eq!(after_second, after_first, "r-3: a second arrival must not re-apply the correction");
        }
        /// Release's twin — pins arm-2 entry consumption with a NONZERO
        /// correction (fold banks 500 as spent; release's arm-2 subtracts it
        /// back out) via the PUBLIC `release()` API called twice. Unlike
        /// reconcile, `release_reservation` carries no upfront row-terminal
        /// precheck (only `release_row`'s own idempotency, which never touches
        /// totals) — the second call's row half is a no-op, but its totals half
        /// still exercises `release_reservation`'s own arm-2 -> arm-3
        /// transition directly. Deleting `release_reservation`'s
        /// `folded_map.remove()` must make the second call re-subtract 500 and
        /// this test die.
        fn release_consumes_its_folded_entry_after_a_fold_with_a_nonzero_delta_r3() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r = reserve(e.ctx(), &b, req("bob", 1, 500), WALL, 0, FOLD_AFTER).expect("admitted");
            reserve(e.ctx(), &b, req("carol", 0, 0), WALL, FOLD_AFTER, FOLD_AFTER).expect("folds seq 1, banks 500");
            let mid = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&mid, "spentUsdMicros"), 500);
            let bob_mid = get_obj(&get_obj(&mid, "bySubject"), "bob");
            assert_eq!(json_dec0(&bob_mid, "calls"), 1, "bob's own +1 from reserve is still held by the fold");

            release(e.ctx(), &b, &r, WALL, FOLD_AFTER + 10, FOLD_AFTER).expect("first release, arm 2");
            let after_first = read_totals(&e, "ws/b", "alice");
            assert_eq!(json_dec0(&after_first, "spentUsdMicros"), 0, "arm 2 reversed the banked 500");
            let bob_after_first = get_obj(&get_obj(&after_first, "bySubject"), "bob");
            assert_eq!(json_dec0(&bob_after_first, "calls"), 0, "r-5: release always decrements calls");

            release(e.ctx(), &b, &r, WALL, FOLD_AFTER + 20, FOLD_AFTER).expect("second release, arm 3");
            let after_second = read_totals(&e, "ws/b", "alice");
            assert_eq!(after_second, after_first, "r-3: a second release must not re-subtract");
        }
        /// `prune_folded_reservations` must run inside EVERY
        /// totals-CAS writer, not just `reserve`'s fold pass — otherwise the
        /// bound is traffic-dependent on reserve() being called again. Three
        /// folded entries age past the horizon; a `reconcile` of an UNRELATED,
        /// still-open reservation is the only totals write that follows — and
        /// it alone must empty `foldedReservations`. Turning the
        /// prune call into a no-op must make this test die.
        fn prune_runs_inside_reconciles_own_totals_cas_not_only_reserves_r4() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            reserve(e.ctx(), &b, req("bob", 1, 100), WALL, 0, FOLD_AFTER).expect("admitted seq 1");
            reserve(e.ctx(), &b, req("bob", 1, 200), WALL, 0, FOLD_AFTER).expect("admitted seq 2");
            reserve(e.ctx(), &b, req("bob", 1, 300), WALL, 0, FOLD_AFTER).expect("admitted seq 3");
            // Folds all three at once (all past the horizon by the same now_ms).
            reserve(e.ctx(), &b, req("carol", 0, 0), WALL, FOLD_AFTER, FOLD_AFTER)
                .expect("folds seq 1-3, admits seq 4");
            let mid = read_totals(&e, "ws/b", "alice");
            let folded_mid = get_obj(&mid, "foldedReservations");
            assert_eq!(
                folded_mid.len(),
                3,
                "three folded entries, none pruned yet (still within the horizon of THIS reserve's now_ms)"
            );

            // A fifth, UNRELATED reservation past the horizon too, then a
            // reconcile of THAT reservation only — never a fresh `reserve()` —
            // is the only writer that follows, so this alone must prune 1-3.
            let r5 = reserve(e.ctx(), &b, req("dana", 1, 50), WALL, FOLD_AFTER, FOLD_AFTER).expect("admitted seq 5");
            reconcile(e.ctx(), &b, r5, ReconcileOutcome::Tier1, WALL, FOLD_AFTER * 3, FOLD_AFTER)
                .expect("reconciles seq 5, unrelated to 1-3");
            let end = read_totals(&e, "ws/b", "alice");
            let folded_end = get_obj(&end, "foldedReservations");
            assert!(folded_end.is_empty(), "r-4: reconcile's own prune must empty the map, got {folded_end:?}");
        }
        crate::tests::test_support::run_cases!(
            release_after_a_reconcile_that_followed_a_fold_is_a_true_no_op_pr4b,
            reconcile_totals_consumes_its_folded_entry_after_a_fold_with_a_nonzero_delta_r3,
            release_consumes_its_folded_entry_after_a_fold_with_a_nonzero_delta_r3,
            prune_runs_inside_reconciles_own_totals_cas_not_only_reserves_r4,
        );
    }

    // ---- STRUCTURAL: seeded sequence-property test -------------------------

    /// A minimal, self-contained, deterministic PRNG (no external `rand`
    /// dependency exists in this crate) — SplitMix64, good enough dispersion
    /// for a bounded test driver, never used outside `#[cfg(test)]`.
    struct SplitMix64(u64);
    impl SplitMix64 {
        fn new(seed: u64) -> Self {
            Self(seed)
        }
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
        fn below(&mut self, bound: u64) -> u64 {
            if bound == 0 {
                0
            } else {
                self.next_u64() % bound
            }
        }
    }

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum RowState {
        Alive,
        Terminal(u128),
    }

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum SlotKind {
        Reconcile,
        Release,
    }

    /// The independent oracle for the STRUCTURAL sequence-property test
    /// A plain, hand-derived mirror of ADR-0095 D6's
    /// rules — it never calls any function under test. Running aggregates
    /// (`spent`, `reserved`, `calls`, per-subject) plus the two auxiliary
    /// maps (`open`, `folded`) needed to decide which of the three arms
    /// applies, plus a per-seq row state for r-2's precheck and fold's m-3
    /// row consultation.
    struct Model {
        spent: u128,
        reserved: u128,
        calls: u128,
        by_subject: BTreeMap<String, (u128, u128, u128)>, // (spent, reserved, calls)
        open: BTreeMap<u128, (String, u128, u128)>,       // seq -> (principal, estimate, reserved_at)
        folded: BTreeMap<u128, (u128, u128)>,             // seq -> (banked, folded_at)
        rows: BTreeMap<u128, RowState>,
    }

    impl Model {
        fn new() -> Self {
            Self {
                spent: 0,
                reserved: 0,
                calls: 0,
                by_subject: BTreeMap::new(),
                open: BTreeMap::new(),
                folded: BTreeMap::new(),
                rows: BTreeMap::new(),
            }
        }

        fn subject(&mut self, p: &str) -> &mut (u128, u128, u128) {
            self.by_subject.entry(p.to_string()).or_insert((0, 0, 0))
        }

        fn prune(&mut self, now_ms: u128, fold_after_ms: u128) {
            self.folded.retain(|_, (_, folded_at)| folded_at.saturating_add(fold_after_ms) > now_ms);
        }

        fn fold(&mut self, now_ms: u128, fold_after_ms: u128) {
            let due: Vec<u128> = self
                .open
                .iter()
                .filter(|(_, (_, _, at))| at.saturating_add(fold_after_ms) <= now_ms)
                .map(|(seq, _)| *seq)
                .collect();
            for seq in due {
                let (principal, estimate, _) = self.open.remove(&seq).expect("just filtered");
                let banked = match self.rows.get(&seq) {
                    Some(RowState::Terminal(settled)) => *settled,
                    _ => estimate,
                };
                self.reserved = self.reserved.saturating_sub(estimate);
                self.spent = self.spent.saturating_add(banked);
                let s = self.subject(&principal);
                s.1 = s.1.saturating_sub(estimate);
                s.0 = s.0.saturating_add(banked);
                self.folded.insert(seq, (banked, now_ms));
            }
        }

        fn reserve(&mut self, seq: u128, principal: &str, estimate: u128, now_ms: u128, fold_after_ms: u128) {
            self.prune(now_ms, fold_after_ms);
            self.fold(now_ms, fold_after_ms);
            self.reserved = self.reserved.saturating_add(estimate);
            self.calls = self.calls.saturating_add(1);
            let s = self.subject(principal);
            s.1 = s.1.saturating_add(estimate);
            s.2 = s.2.saturating_add(1);
            self.open.insert(seq, (principal.to_string(), estimate, now_ms));
            self.rows.insert(seq, RowState::Alive);
        }

        /// The totals-only half shared by a real `reconcile()` and a
        /// simulated crash (`reconcile_totals` called directly, row
        /// untouched).
        fn reconcile_totals_arms(
            &mut self,
            seq: u128,
            principal: &str,
            estimate: u128,
            actual: u128,
            now_ms: u128,
            fold_after_ms: u128,
        ) {
            self.prune(now_ms, fold_after_ms);
            if self.open.remove(&seq).is_some() {
                self.reserved = self.reserved.saturating_sub(estimate);
                self.spent = self.spent.saturating_add(actual);
                let s = self.subject(principal);
                s.1 = s.1.saturating_sub(estimate);
                s.0 = s.0.saturating_add(actual);
            } else if let Some((banked, _)) = self.folded.remove(&seq) {
                let corrected = if actual >= banked {
                    self.spent.saturating_add(actual - banked)
                } else {
                    self.spent.saturating_sub(banked - actual)
                };
                self.spent = corrected;
                let s = self.subject(principal);
                let sub_corrected = if actual >= banked {
                    s.0.saturating_add(actual - banked)
                } else {
                    s.0.saturating_sub(banked - actual)
                };
                s.0 = sub_corrected;
            }
            // else: arm 3, no totals change.
        }

        /// A full `reconcile()`: r-2's upfront row precheck, then the
        /// totals arms (only if the row wasn't already terminal), then the
        /// row is always (re)written terminal.
        fn reconcile(
            &mut self,
            seq: u128,
            principal: &str,
            estimate: u128,
            actual: u128,
            now_ms: u128,
            fold_after_ms: u128,
        ) {
            if let Some(RowState::Terminal(_)) = self.rows.get(&seq) {
                return; // r-2: a pure no-op, no totals CAS at all.
            }
            self.reconcile_totals_arms(seq, principal, estimate, actual, now_ms, fold_after_ms);
            self.rows.insert(seq, RowState::Terminal(actual));
        }

        /// A full `release()`: the row half (idempotent — a no-op if
        /// already terminal), then `release_reservation`'s three arms (NO
        /// row precheck — it decides from totals alone).
        fn release(&mut self, seq: u128, principal: &str, estimate: u128, now_ms: u128, fold_after_ms: u128) {
            if !matches!(self.rows.get(&seq), Some(RowState::Terminal(_))) {
                self.rows.insert(seq, RowState::Terminal(0));
            }
            self.prune(now_ms, fold_after_ms);
            if self.open.remove(&seq).is_some() {
                self.reserved = self.reserved.saturating_sub(estimate);
                self.calls = self.calls.saturating_sub(1);
                let s = self.subject(principal);
                s.1 = s.1.saturating_sub(estimate);
                s.2 = s.2.saturating_sub(1);
            } else if let Some((banked, _)) = self.folded.remove(&seq) {
                self.spent = self.spent.saturating_sub(banked);
                self.calls = self.calls.saturating_sub(1);
                let s = self.subject(principal);
                s.0 = s.0.saturating_sub(banked);
                s.2 = s.2.saturating_sub(1);
            }
            // else: arm 3, no totals change.
        }

        /// Simulated crash: `release_row` alone, totals untouched.
        fn crash_release_row_only(&mut self, seq: u128) {
            if !matches!(self.rows.get(&seq), Some(RowState::Terminal(_))) {
                self.rows.insert(seq, RowState::Terminal(0));
            }
        }
    }

    fn assert_property_invariants(e: &WasmtimeExecutor, model: &Model, seed: u64, step: usize) {
        let live = read_totals(e, "ws/p", "alice");
        assert_eq!(
            json_dec0(&live, "reservedUsdMicros"),
            model.reserved,
            "seed {seed} step {step}: reservedUsdMicros mismatch"
        );
        assert_eq!(json_dec0(&live, "spentUsdMicros"), model.spent, "seed {seed} step {step}: spentUsdMicros mismatch");
        assert_eq!(json_dec0(&live, "calls"), model.calls, "seed {seed} step {step}: calls mismatch");
        let live_by_subject = get_obj(&live, "bySubject");
        for (p, (m_spent, m_reserved, m_calls)) in &model.by_subject {
            let entry = get_obj(&live_by_subject, p);
            assert_eq!(json_dec0(&entry, "spentUsdMicros"), *m_spent, "seed {seed} step {step}: {p} spent mismatch");
            assert_eq!(
                json_dec0(&entry, "reservedUsdMicros"),
                *m_reserved,
                "seed {seed} step {step}: {p} reserved mismatch"
            );
            assert_eq!(json_dec0(&entry, "calls"), *m_calls, "seed {seed} step {step}: {p} calls mismatch");
        }
    }

    /// Runs one deterministic random sequence for `seed`: 1-6 reservations,
    /// interleaved reserve / fold (via time past the horizon) / reconcile
    /// (Tier0/1/2, held==usd and held!=usd) / release / crash-between-writes
    /// (the same seams PR1/PR2/PR8 and the existing crash-retry tests use) /
    /// retry-of-the-same-call / prune (via time past the horizon, exercised
    /// inside every writer per r-4) — asserting the oracle after every step,
    /// then driving every slot to a real terminal resolution and checking
    /// the closing invariant.
    fn run_one_property_sequence(seed: u64) {
        let mut rng = SplitMix64::new(seed.wrapping_mul(0x2545_F491_4F6C_DD1D).wrapping_add(1));
        let e = exec();
        seed_state(
            &e,
            "ws/p",
            "alice",
            BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
        );
        let b = resolve_budget(e.ctx(), Some("ws/p"), "alice").expect("resolves");
        let owner = owner_p("alice");
        let mut model = Model::new();
        let n = 1 + rng.below(6) as usize; // 1..=6
        let principals = ["bob", "carol", "dana", "erin", "frank", "grace"];

        let mut reservations: Vec<Option<Reservation>> = vec![None; n];
        let mut estimates: Vec<u128> = vec![0; n];
        let mut principal_of: Vec<String> = vec![String::new(); n];
        let mut kind: Vec<Option<SlotKind>> = vec![None; n];
        let mut planned_outcome: Vec<Option<(u128, u8)>> = vec![None; n];

        let mut now_ms: u128 = 0;
        let mut reserved_count = 0usize;
        let max_steps = 80;

        for step in 0..max_steps {
            now_ms += if rng.below(3) == 0 {
                FOLD_AFTER + rng.below(FOLD_AFTER as u64) as u128
            } else {
                rng.below(500) as u128
            };

            let can_reserve = reserved_count < n;
            let all_terminal = reserved_count == n && (0..n).all(|i| kind[i].is_some());
            if all_terminal && !can_reserve {
                break;
            }

            let candidates: Vec<usize> = (0..n).filter(|&i| reservations[i].is_some()).collect();
            let pick_reserve = can_reserve && (candidates.is_empty() || rng.below(3) == 0);

            if pick_reserve {
                let slot = reserved_count;
                let principal = principals[slot % principals.len()].to_string();
                let estimate = 1 + rng.below(1000) as u128;
                let r = reserve(e.ctx(), &b, req(&principal, 1, estimate), WALL, now_ms, FOLD_AFTER).expect("admitted");
                model.reserve(r.seq, &principal, estimate, now_ms, FOLD_AFTER);
                estimates[slot] = estimate;
                principal_of[slot] = principal;
                reservations[slot] = Some(r);
                reserved_count += 1;
                assert_property_invariants(&e, &model, seed, step);
                continue;
            }

            let idx = candidates[rng.below(candidates.len() as u64) as usize];
            let seq = reservations[idx].as_ref().expect("reserved").seq;
            let estimate = estimates[idx];
            let principal = principal_of[idx].clone();

            // s-2: UNCONDITIONAL — the original
            // same-kind restriction (reconcile-kind slots could only ever
            // draw 0/2 again, release-kind only 1/3) meant a slot could
            // never see BOTH a reconcile and a release, so r-2's own
            // precheck (a reconcile arriving at an already-terminal,
            // released row) had no way to fire from this driver. Any op is
            // now legal on any slot at any time, including a real
            // reconcile()/release() arriving at an already-terminal row —
            // both the SUT (r-2's precheck; `release_reservation`'s
            // consult-totals-not-row decision) and the model (`reconcile`'s
            // own terminal-row precheck; `release`'s already-terminal
            // no-overwrite) handle that idempotently by construction.
            let op = rng.below(4); // 0=reconcile,1=release,2=crash-reconcile-totals-only,3=crash-release-row-only

            match op {
                0 | 2 => {
                    let (actual, tag) = *planned_outcome[idx].get_or_insert_with(|| match rng.below(3) {
                        0 => (0u128, 0u8),
                        1 => (estimate, 1u8),
                        _ => (rng.below((estimate * 2).max(1) as u64) as u128, 2u8),
                    });
                    if op == 0 {
                        let outcome = match tag {
                            0 => ReconcileOutcome::Tier0,
                            1 => ReconcileOutcome::Tier1,
                            _ => ReconcileOutcome::Tier2 {
                                input_tokens: 0,
                                output_tokens: 0,
                                cache_read_tokens: 0,
                                usd_micros: actual,
                            },
                        };
                        let r = reservations[idx].clone().expect("reserved");
                        reconcile(e.ctx(), &b, r, outcome, WALL, now_ms, FOLD_AFTER).expect("reconcile");
                    } else {
                        let r = reservations[idx].clone().expect("reserved");
                        reconcile_totals(e.ctx(), &b, &owner, &r, actual, WALL, now_ms, FOLD_AFTER)
                            .expect("crash: totals only");
                    }
                    // s-2: op==2 is the crash-reconcile-totals-only path —
                    // the SUT's `reconcile_totals()` leaves the row
                    // untouched (Alive), so the oracle must call the
                    // totals-only arm, never the full `reconcile()` (which
                    // also marks the row Terminal). Using the wrong oracle
                    // call here previously made the model diverge from the
                    // SUT on any row that later saw a real `reconcile()`
                    // or `release()` after this crash: the model believed
                    // the row was already terminal and took the
                    // already-terminal branch, while the real row was
                    // still Alive and took the opposite one.
                    if op == 0 {
                        model.reconcile(seq, &principal, estimate, actual, now_ms, FOLD_AFTER);
                    } else {
                        model.reconcile_totals_arms(seq, &principal, estimate, actual, now_ms, FOLD_AFTER);
                    }
                    kind[idx] = Some(SlotKind::Reconcile);
                }
                1 => {
                    let r = reservations[idx].clone().expect("reserved");
                    release(e.ctx(), &b, &r, WALL, now_ms, FOLD_AFTER).expect("release");
                    model.release(seq, &principal, estimate, now_ms, FOLD_AFTER);
                    kind[idx] = Some(SlotKind::Release);
                }
                _ => {
                    release_row(e.ctx(), &b, &owner, seq, now_ms, WALL).expect("crash: row only");
                    model.crash_release_row_only(seq);
                    kind[idx] = Some(SlotKind::Release);
                }
            }
            assert_property_invariants(&e, &model, seed, step);
        }

        // Drive every remaining slot to a real terminal resolution so the
        // closing invariant is meaningful.
        for idx in 0..n {
            if reservations[idx].is_none() {
                continue;
            }
            let seq = reservations[idx].as_ref().unwrap().seq;
            let estimate = estimates[idx];
            let principal = principal_of[idx].clone();
            now_ms += FOLD_AFTER;
            match kind[idx] {
                Some(SlotKind::Release) => {
                    let r = reservations[idx].clone().unwrap();
                    release(e.ctx(), &b, &r, WALL, now_ms, FOLD_AFTER).expect("final release");
                    model.release(seq, &principal, estimate, now_ms, FOLD_AFTER);
                }
                _ => {
                    let (actual, _tag) = *planned_outcome[idx].get_or_insert((estimate, 1));
                    let outcome = ReconcileOutcome::Tier2 {
                        input_tokens: 0,
                        output_tokens: 0,
                        cache_read_tokens: 0,
                        usd_micros: actual,
                    };
                    let r = reservations[idx].clone().unwrap();
                    reconcile(e.ctx(), &b, r, outcome, WALL, now_ms, FOLD_AFTER).expect("final reconcile");
                    model.reconcile(seq, &principal, estimate, actual, now_ms, FOLD_AFTER);
                }
            }
            // s-2: cross-kind interleaving (the now-unconditional op draw
            // above) can leave a slot's ROW permanently terminal via
            // op==3's crash_release_row_only while a LATER op==0 landed on
            // that already-terminal row and was r-2's pure no-op — such a
            // call can never touch totals, so a stray `openReservations`/
            // `foldedReservations` entry for this seq can survive every
            // `kind[idx]`-dispatched call above. Only `release()`'s totals
            // arm (decided from open/folded presence alone, never from the
            // row — see `release_reservation`'s doc comment) can still
            // sweep it, so always finish with one: a genuine no-op on both
            // the SUT and the model once the row and totals already agree.
            let r = reservations[idx].clone().unwrap();
            release(e.ctx(), &b, &r, WALL, now_ms, FOLD_AFTER).expect("final sweep release");
            model.release(seq, &principal, estimate, now_ms, FOLD_AFTER);
        }
        assert_property_invariants(&e, &model, seed, 999);

        let end = read_totals(&e, "ws/p", "alice");
        assert_eq!(
            json_dec0(&end, "reservedUsdMicros"),
            0,
            "seed {seed}: reserved must be 0 once every call is terminal"
        );
        assert_eq!(model.reserved, 0, "seed {seed}: the oracle itself must also land at reserved 0");
        let open_end = get_obj(&end, "openReservations");
        assert!(open_end.is_empty(), "seed {seed}: openReservations must be empty, got {open_end:?}");
        let by_subject_end = get_obj(&end, "bySubject");
        for p in principal_of.iter().filter(|p| !p.is_empty()) {
            let entry = get_obj(&by_subject_end, p);
            assert_eq!(json_dec0(&entry, "reservedUsdMicros"), 0, "seed {seed}: {p}'s reserved must be 0");
        }
    }

    #[test]
    fn fold_expireds_own_prune_cases() {
        /// The prune call
        /// INSIDE `fold_expired` itself (`budget.rs:765`, reached only through
        /// `reserve`) had zero test surface — the other two writers' prune
        /// calls (`reconcile_totals`, `release_reservation`) are pinned above
        /// and by the property test, but a workload with NO reconcile/release
        /// at all (every call abandoned, only ever `reserve`d) is the one shape
        /// `MpruneFold` (deleting that one line) survives 838/838 against.
        /// Every writer here is `reserve` — never `reconcile`/`release` — so a
        /// died assertion can only be `fold_expired`'s own internal prune.
        fn fold_expireds_own_prune_call_bounds_a_reserve_only_workload_s1() {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([("totals".to_string(), serde_json::Value::from(totals_str(&base_totals(0))))]),
            );
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            reserve(e.ctx(), &b, req("bob", 1, 100), WALL, 0, FOLD_AFTER).expect("admitted seq 1");
            reserve(e.ctx(), &b, req("carol", 1, 100), WALL, 1, FOLD_AFTER).expect("admitted seq 2");
            // Folds seq 1 (0 + FOLD_AFTER <= FOLD_AFTER) but NOT seq 2 (1 +
            // FOLD_AFTER > FOLD_AFTER) — the prune at the TOP of this call sees
            // an empty `foldedReservations` (nothing folded yet), so it is a
            // no-op here; this call's OWN fold is what populates the map.
            reserve(e.ctx(), &b, req("dana", 1, 100), WALL, FOLD_AFTER, FOLD_AFTER)
                .expect("admitted seq 3, folds seq 1");
            let mid = read_totals(&e, "ws/b", "alice");
            let folded_mid = get_obj(&mid, "foldedReservations");
            assert_eq!(folded_mid.len(), 1, "only seq 1 folded so far: {folded_mid:?}");

            // A fourth `reserve`, and ONLY a reserve — no reconcile, no release
            // anywhere in this test — at 2×FOLD_AFTER: seq 1's foldedAt
            // (FOLD_AFTER) + FOLD_AFTER == now_ms, past its own horizon, so
            // THIS call's prune (at the top of `fold_expired`, before its own
            // fold-open-entries pass) must remove it. Seq 2 ages into fold in
            // this SAME pass (never immediately pruned, per this function's own
            // doc comment) and is expected to remain.
            reserve(e.ctx(), &b, req("eve", 1, 100), WALL, FOLD_AFTER * 2, FOLD_AFTER)
                .expect("admitted seq 4, prunes seq 1, folds seq 2");
            let end = read_totals(&e, "ws/b", "alice");
            let folded_end = get_obj(&end, "foldedReservations");
            assert!(
                !folded_end.contains_key("1"),
                "s-1: fold_expired's own prune must remove seq 1 with no reconcile/release ever \
                 called, got {folded_end:?}"
            );
            assert!(
                folded_end.contains_key("2"),
                "seq 2 folded in the SAME pass must survive it (never immediately pruned): \
                 {folded_end:?}"
            );
        }
        /// STRUCTURAL: 320 deterministically seeded random
        /// sequences (seeds `0..320`), each over 1-6 reservations, exercised
        /// against the independent oracle above. A fold that records only `estimate` surfaces almost
        /// immediately.
        fn budget_plane_sequence_property_holds_the_oracle_over_320_random_sequences() {
            const SEEDS: u64 = 320;
            for seed in 0..SEEDS {
                run_one_property_sequence(seed);
            }
        }
        crate::tests::test_support::run_cases!(
            fold_expireds_own_prune_call_bounds_a_reserve_only_workload_s1,
            budget_plane_sequence_property_holds_the_oracle_over_320_random_sequences,
        );
    }

    // ---- a stored member the budget's owner may not read ----------------------

    /// Every member of `<b>/state` the host reads, the pre-envelope ones it refuses included.
    fn full_state() -> crate::store::Attrs {
        BTreeMap::from([
            ("totals".to_string(), json!(totals_str(&base_totals(0)))),
            ("periodSeconds".to_string(), json!("3600")),
            ("ceilingCalls".to_string(), json!("100")),
            ("ceilingUsdMicros".to_string(), json!("100000")),
            ("subCeilings".to_string(), json!(json!({"bob": {"ceilingUsdMicros": "100000"}}).to_string())),
            ("note".to_string(), json!("n")),
        ])
    }

    fn hide_from_owner(e: &WasmtimeExecutor, member: &str) {
        let read = vec![crate::policy::Subject::Sub("carol".into())];
        crate::tests::test_support::declare_members(e, "ws/{b}/state:edit", &[member], read);
    }

    /// The one refusal, whatever the member: `budget-unconfigured`, the member only in the log.
    fn assert_withheld(member: &str, r: Result<(), InvokeError>, events: &[(String, String)]) -> String {
        let e = r.expect_err(member);
        assert_eq!(refused_code(&e), BUDGET_UNCONFIGURED, "{member}");
        let detail = refused_detail(&e).to_string();
        assert!(!detail.contains(member), "the answer names {member}: {detail}");
        let line = events
            .iter()
            .find(|(t, _)| t == crate::telemetry::facade::TARGET_GUEST_AUDIT_LLM)
            .unwrap_or_else(|| panic!("{member}: no log line: {events:?}"));
        assert!(line.1.contains(&format!("members='{member}'")) && line.1.contains("ws/b/state"), "{}", line.1);
        detail
    }

    #[test]
    fn a_stored_budget_member_the_owner_may_not_read_cases() {
        const MEMBERS: [&str; 5] = ["totals", "periodSeconds", "ceilingCalls", "ceilingUsdMicros", "subCeilings"];
        fn resolve_refuses_each_member_without_naming_it() {
            let mut details = std::collections::BTreeSet::new();
            for member in MEMBERS.into_iter().chain(["periodStart", "spentUsdMicros", "calls", "bySubject"]) {
                let e = exec();
                let mut state = full_state();
                state.entry(member.to_string()).or_insert(json!("0"));
                seed_state(&e, "ws/b", "alice", state);
                hide_from_owner(&e, member);
                let (r, events) =
                    crate::tests::test_support::logged(|| resolve_budget(e.ctx(), Some("ws/b"), "alice").map(|_| ()));
                details.insert(assert_withheld(member, r, &events));
            }
            assert_eq!(details.len(), 1, "one answer for every member: {details:?}");
        }
        /// The declaration lands between the resolve and the reserve: the reserve reads the record again.
        fn reserve_refuses_each_member_and_writes_nothing() {
            for tier in [0, 1] {
                for member in MEMBERS {
                    let store: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
                    let e = WasmtimeExecutor::new(store.clone()).expect("executor");
                    let stored = || store.get_attrs("ws/b/state").expect("state");
                    seed_state(&e, "ws/b", "alice", full_state());
                    let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
                    hide_from_owner(&e, member);
                    let before = stored();
                    let (r, events) = crate::tests::test_support::logged(|| {
                        reserve(e.ctx(), &b, req("bob", tier, 10), WALL, 1_000, FOLD_AFTER).map(|_| ())
                    });
                    assert_withheld(member, r, &events);
                    assert_eq!(stored(), before, "{member}: a refused reserve writes nothing");
                }
            }
        }
        /// The wider pattern's list leaves the owner out, the other one does not: the member is withheld.
        fn resolve_refuses_a_member_one_of_two_declarations_hides() {
            let e = exec();
            seed_state(&e, "ws/b", "alice", full_state());
            hide_from_owner(&e, "ceilingCalls");
            let public = vec![crate::policy::Subject::Public];
            crate::tests::test_support::declare_members(&e, "ws/b/state:open", &["ceilingCalls"], public);
            let (r, events) =
                crate::tests::test_support::logged(|| resolve_budget(e.ctx(), Some("ws/b"), "alice").map(|_| ()));
            assert_withheld("ceilingCalls", r, &events);
        }
        fn a_readable_record_and_an_unstored_member_are_as_before() {
            // `note` is stored and not the host's; the ceilings are declared but not stored.
            for (state, hidden) in [
                (full_state(), "note"),
                (BTreeMap::from([("totals".to_string(), json!(totals_str(&base_totals(0))))]), "ceilingCalls"),
                (BTreeMap::from([("totals".to_string(), json!(totals_str(&base_totals(0))))]), "periodSeconds"),
            ] {
                let e = exec();
                seed_state(&e, "ws/b", "alice", state);
                hide_from_owner(&e, hidden);
                let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect(hidden);
                reserve(e.ctx(), &b, req("bob", 1, 10), WALL, 1_000, FOLD_AFTER).expect(hidden);
            }
        }
        /// A reservation made while the record was readable still settles.
        fn an_open_reservation_reconciles_after_a_ceiling_became_unreadable() {
            let e = exec();
            seed_state(&e, "ws/b", "alice", full_state());
            let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
            let r = reserve(e.ctx(), &b, req("bob", 1, 10), WALL, 1_000, FOLD_AFTER).expect("admitted");
            hide_from_owner(&e, "ceilingUsdMicros");
            reconcile(e.ctx(), &b, r, ReconcileOutcome::Tier1, WALL, 2_000, FOLD_AFTER).expect("settles");
            assert_eq!(json_dec0(&read_totals(&e, "ws/b", "alice"), "spentUsdMicros"), 10);
        }
        crate::tests::test_support::run_cases!(
            resolve_refuses_each_member_without_naming_it,
            reserve_refuses_each_member_and_writes_nothing,
            resolve_refuses_a_member_one_of_two_declarations_hides,
            a_readable_record_and_an_unstored_member_are_as_before,
            an_open_reservation_reconciles_after_a_ceiling_became_unreadable,
        );
    }

    // ---- an inherited value or a default the budget's owner may not read -------

    #[test]
    fn a_budget_value_from_elsewhere_the_owner_may_not_read_cases() {
        use crate::policy::Subject;
        use crate::tests::fault_store_tests::FaultStore;
        const OPEN: &str = r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#;
        const CLOSED: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
        /// Below the estimate of the reservation, and far above it.
        const LIMIT: &str = "5";
        const WIDE: &str = "100000";

        struct Placed {
            what: &'static str,
            /// `$policy` and `ceilingUsdMicros` of `ws/b`, which carol owns.
            above: Option<(&'static str, &'static str)>,
            read: Subject,
            default: Option<&'static str>,
            logged: &'static str,
        }

        /// Ceilings alice may not read on her own budget.
        fn hidden() -> [Placed; 4] {
            let inherited = "ceilingUsdMicros(inherited:ws/b)";
            [
                Placed {
                    what: "default",
                    above: None,
                    read: Subject::Sub("carol".into()),
                    default: Some(LIMIT),
                    logged: "ceilingUsdMicros(default)",
                },
                Placed {
                    what: "closed ancestor",
                    above: Some((CLOSED, LIMIT)),
                    read: Subject::Public,
                    default: None,
                    logged: inherited,
                },
                Placed {
                    what: "read list",
                    above: Some((OPEN, LIMIT)),
                    read: Subject::Sub("carol".into()),
                    default: None,
                    logged: inherited,
                },
                Placed {
                    what: "wider default",
                    above: Some((CLOSED, LIMIT)),
                    read: Subject::Public,
                    default: Some(WIDE),
                    logged: inherited,
                },
            ]
        }

        /// alice's budget with no ceiling of its own; [`declare`] adds the declaration.
        fn budget_under(p: &Placed) -> (Arc<FaultStore>, WasmtimeExecutor) {
            let store = FaultStore::new(Arc::new(MemStore::new()));
            let e = WasmtimeExecutor::new(store.clone()).expect("executor");
            let mut state = full_state();
            state.remove("ceilingUsdMicros");
            state.remove("subCeilings");
            seed_state(&e, "ws/b", "alice", state);
            if let Some((policy, value)) = p.above {
                let attrs = [("$owner", "carol"), ("$policy", policy), ("ceilingUsdMicros", value)];
                let attrs = attrs.map(|(k, v)| (k.to_string(), json!(v))).into();
                crate::store::Store::put_attrs(&*store, "ws/b", &attrs).expect("seed");
            }
            (store, e)
        }
        fn declare(e: &WasmtimeExecutor, p: &Placed) {
            let route = "ws/{b}/state:edit";
            crate::tests::test_support::declare_inherited(e, route, &["ceilingUsdMicros"], p.read.clone(), p.default);
        }
        fn assert_refused(p: &Placed, r: Result<(), InvokeError>, events: &[(String, String)]) -> String {
            let e = r.expect_err(p.what);
            assert_eq!(refused_code(&e), BUDGET_UNCONFIGURED, "{}", p.what);
            let logged = format!("members='{}'", p.logged);
            let named = |(t, m): &(String, String)| {
                t == crate::telemetry::facade::TARGET_GUEST_AUDIT_LLM && m.contains(&logged) && m.contains("ws/b/state")
            };
            assert!(events.iter().any(named), "{}: {events:?}", p.what);
            refused_detail(&e).to_string()
        }

        fn it_refuses_the_resolve_with_the_answer_for_a_stored_member() {
            let e = exec();
            seed_state(&e, "ws/b", "alice", full_state());
            hide_from_owner(&e, "periodSeconds");
            let stored = resolve_budget(e.ctx(), Some("ws/b"), "alice").map(|_| ()).expect_err("stored and hidden");
            for p in hidden() {
                let (store, e) = budget_under(&p);
                declare(&e, &p);
                let from = store.get_attrs_log().len();
                let (r, events) =
                    crate::tests::test_support::logged(|| resolve_budget(e.ctx(), Some("ws/b"), "alice").map(|_| ()));
                assert_eq!(assert_refused(&p, r, &events), refused_detail(&stored), "{}", p.what);
                let reads = store.get_attrs_log()[from..].iter().filter(|x| *x == "ws/b").count();
                assert_eq!(reads, 1, "{}: the ancestor is read once", p.what);
            }
        }
        fn it_refuses_the_reserve_and_writes_nothing() {
            for p in hidden() {
                let (store, e) = budget_under(&p);
                let stored = || crate::store::Store::get_attrs(&*store, "ws/b/state").expect("state");
                let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
                declare(&e, &p);
                let before = stored();
                let (r, events) = crate::tests::test_support::logged(|| {
                    reserve(e.ctx(), &b, req("bob", 1, 10), WALL, 1_000, FOLD_AFTER).map(|_| ())
                });
                assert_refused(&p, r, &events);
                assert_eq!(stored(), before, "{}: a refused reserve writes nothing", p.what);
            }
        }
        fn a_ceiling_the_owner_may_read_binds_as_before() {
            for (what, above, default) in [
                ("default", None, Some(LIMIT)),
                ("ancestor", Some((OPEN, LIMIT)), None),
                ("nearest", Some((OPEN, LIMIT)), Some(WIDE)),
            ] {
                let p = Placed { what, above, read: Subject::Public, default, logged: "" };
                let (_, e) = budget_under(&p);
                declare(&e, &p);
                let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect(what);
                let r = reserve(e.ctx(), &b, req("bob", 1, 10), WALL, 1_000, FOLD_AFTER).map(|_| ());
                assert_eq!(refused_code(&r.expect_err(what)), BUDGET_EXHAUSTED, "{what}");
            }
        }
        crate::tests::test_support::run_cases!(
            it_refuses_the_resolve_with_the_answer_for_a_stored_member,
            it_refuses_the_reserve_and_writes_nothing,
            a_ceiling_the_owner_may_read_binds_as_before,
        );
    }
}
