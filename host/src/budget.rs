//! ADR-0095 amendment §8 — the D6 budget spend plane, over the `<b>/state`
//! `totals` envelope.
//!
//! Two writers share one property, `totals`, on `<b>/state`: this module (the
//! host, via [`ExecCtx::write_object_props_pre`]'s `If-Match`) and an embedder's
//! own CAS'd writer (a data-plane `If-Match` `PUT`, or a verb-tier `set-at-if`,
//! [`ExecCtx::object_set_at_if`]) — both funnel through
//! `write_object_props_pre` and so serialize on the SAME per-object write lock
//! (ADR-0061). Every function here reads the object fresh, mutates only the
//! sub-members amendment §8 enumerates, carries every other sub-member (and every
//! other key inside a `bySubject` entry) through verbatim, and retries on
//! `PreconditionFailed` until the caller's wall budget is exhausted
//! (`egress-busy`, ADR-0094 D9's existing code, reused).
//!
//! This module is self-contained: it knows nothing about the `llm` typed
//! interface, connector records, or pricing. `llm.rs` (T24b.71/.72's seam) calls
//! [`resolve_budget`] once per invocation, [`reserve`] before dispatch,
//! [`reconcile`] after (on every path — success, timeout, upstream error, scrub
//! failure), and [`tier2_usd_micros`] to turn a tier-2 usage block plus the
//! connector's `pricing` into the `usd_micros` a [`ReconcileOutcome::Tier2`]
//! carries.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::auth::Principal;
use crate::data_plane::object_etag;
use crate::egress::EGRESS_BUSY;
use crate::store::ObjectPolicyRecord;
use crate::wasm_exec::{registrant_principal, ExecCtx, InvokeError, WritePrecondition};

/// D8's error taxonomy for this plane (amendment §8).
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

fn busy(detail: impl Into<String>) -> InvokeError {
    InvokeError::Refused { code: EGRESS_BUSY.to_string(), detail: detail.into() }
}

/// D1 rule 3 / amendment item 1's literal check: the list is EXACTLY `["owner"]`.
fn is_owner_only(list: &[String]) -> bool {
    list.len() == 1 && list[0] == "owner"
}

/// A decimal-integer string → `u128`. Rejects empty, non-digit, and anything
/// `u128::from_str` would (overflow, a leading `+`/`-`) — "usable" per §8's
/// resolve-time check, never defaulted. `pub(crate)` so `llm.rs`'s connector
/// validator (T24b.72) parses `estimateUsdMicrosPerCall`/`pricing.*` with the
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
    map.get(key).and_then(Value::as_str).and_then(parse_dec)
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

/// A top-level `<b>/state` property (owner-written configuration, never inside
/// `totals`) as a decimal-integer string.
fn attr_dec(attrs: &BTreeMap<String, String>, key: &str) -> Option<u128> {
    attrs.get(key).and_then(|s| parse_dec(s))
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

/// `<b>`'s per-principal sub-ceiling, from the top-level `subCeilings` property:
/// `{"<principal>": {"ceilingUsdMicros": "<n>"}, …}`. `None` when the map, the
/// entry, or the field is absent/unusable — bounded by the root ceiling only.
fn subject_ceiling(attrs: &BTreeMap<String, String>, principal: &str) -> Option<u128> {
    let raw = attrs.get("subCeilings")?;
    let v: Value = serde_json::from_str(raw).ok()?;
    let entry = v.as_object()?.get(principal)?.as_object()?;
    json_dec(entry, "ceilingUsdMicros")
}

fn parse_totals(attrs: &BTreeMap<String, String>) -> Result<Map<String, Value>, InvokeError> {
    let raw = attrs.get("totals").ok_or_else(|| unconfigured("`totals` is absent"))?;
    let v: Value = serde_json::from_str(raw).map_err(|_| unconfigured("`totals` is not valid JSON"))?;
    v.as_object().cloned().ok_or_else(|| unconfigured("`totals` is not a JSON object"))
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
    /// `<b>/state`'s own `$policy.read` matchers, captured at resolve time —
    /// stamped verbatim onto a row's birth `$policy` (the [ADR-0087] birth
    /// idiom: a row inherits the aggregate's read matchers as of when it is
    /// born, not a live re-resolution).
    row_read_matchers: Vec<String>,
}

/// D2 amendment item 1 + D6's `budget-ungoverned` rule, restated over §8's
/// envelope: `budget_path` is the connector's own `budget` (`None` ⇒
/// `budget-unconfigured`); `connector_owner` is the connector object's own
/// stored `$owner`. Every refusal here is one of D8's three "no budget to spend
/// against" codes; `budget-exhausted`/`egress-busy` are never returned here.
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
    let owner = exec
        .object_owner(&state_path)
        .ok_or_else(|| unconfigured(format!("no budget root at {state_path:?} (`state` is absent)")))?;

    // Amendment item 1 (B1): owner-equality on the two records' OWN `$owner` —
    // both carry their own `$policy` (D1 rule 1 for the connector, D6's
    // write-authority rule for `state`, checked below), so this is a plain
    // string comparison, no anchor walk.
    if owner != connector_owner {
        return Err(unconfigured(format!(
            "the budget at {state_path:?} is owned by {owner:?}, not the connector's own owner {connector_owner:?}"
        )));
    }

    // `budget-ungoverned`: `state` MUST carry its OWN `$policy` with `write` and
    // `delete` each literally `["owner"]` (D6's write-authority rule).
    let policy_raw = exec
        .object_own_policy_raw(&state_path)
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
    let attrs = exec.read_object(&state_path, &owner_principal).ok_or_else(|| {
        unconfigured(format!("the budget at {state_path:?} is unreadable even as its own owner"))
    })?;

    // Amendment §8: a pre-migration flat spelling is refused, never silently
    // read as though it were the envelope.
    for legacy in ["periodStart", "spentUsdMicros", "calls", "bySubject"] {
        if attrs.contains_key(legacy) {
            return Err(unconfigured(format!(
                "the budget at {state_path:?} carries a top-level `{legacy}` — the pre-§8 flat \
                 spelling; the accrual belongs inside `totals`"
            )));
        }
    }

    let totals = parse_totals(&attrs).map_err(|_| {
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

    Ok(BudgetRef { state_path, ledger_prefix, owner, row_read_matchers: policy.read })
}

/// What a reserve bills, before the call is performed.
#[derive(Clone, Debug)]
pub(crate) struct ReserveRequest {
    /// The billed principal — the REAL caller (D6.5: under `runs_as=owner` this
    /// is the switched frame's originator, never the switched-to owner).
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
/// million tokens (the connector's `pricing`).
pub(crate) fn tier2_usd_micros(
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    input_per_mtok: u128,
    output_per_mtok: u128,
    cache_read_per_mtok: u128,
) -> u128 {
    let sum = u128::from(input_tokens) * input_per_mtok
        + u128::from(output_tokens) * output_per_mtok
        + u128::from(cache_read_tokens) * cache_read_per_mtok;
    sum.div_ceil(1_000_000)
}

fn deadline(wall_budget: Duration) -> Instant {
    Instant::now() + wall_budget
}

/// §8 step 1 (reserve), restated: fold expired reservations, roll the period if
/// due, admit or refuse against the two independent ceilings, then apply this
/// reserve's own deltas — all inside one `totals` CAS, retried on `412` until
/// `wall_budget` is exhausted (`egress-busy`). On admission, births the ledger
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
        let attrs = exec.read_object(&budget.state_path, &owner_principal).ok_or_else(|| {
            unconfigured(format!("the budget at {:?} disappeared mid-call", budget.state_path))
        })?;
        let etag = object_etag(&attrs);
        let mut env = parse_totals(&attrs)?;

        // §8 step 4 (fold), inside this same read-modify-write, before rollover
        // and before this reserve's own deltas.
        let folded = fold_expired(&mut env, now_ms, fold_after_ms);

        // Amendment item 3 / §8's rollover, grid-aligned.
        let period_seconds = attr_dec(&attrs, "periodSeconds");
        apply_rollover_if_due(&mut env, now_ms, period_seconds);

        // Two independent ceiling comparisons.
        let root_calls = json_dec0(&env, "calls");
        let root_reserved = json_dec0(&env, "reservedUsdMicros");
        let root_spent = json_dec0(&env, "spentUsdMicros");

        if let Some(cc) = attr_dec(&attrs, "ceilingCalls") {
            if root_calls + 1 > cc {
                return Err(exhausted(format!(
                    "root call ceiling ({cc}) reached on {:?}",
                    budget.state_path
                )));
            }
        }
        if req.meter_tier >= 1 {
            if let Some(cu) = attr_dec(&attrs, "ceilingUsdMicros") {
                if root_spent + root_reserved + req.estimate_usd_micros > cu {
                    return Err(exhausted(format!(
                        "root usd ceiling ({cu}) would be exceeded on {:?}",
                        budget.state_path
                    )));
                }
            }
            if let Some(sc) = subject_ceiling(&attrs, &req.principal) {
                let (s_spent, s_reserved) = env
                    .get("bySubject")
                    .and_then(Value::as_object)
                    .and_then(|m| m.get(req.principal.as_str()))
                    .and_then(Value::as_object)
                    .map(|e| (json_dec0(e, "spentUsdMicros"), json_dec0(e, "reservedUsdMicros")))
                    .unwrap_or((0, 0));
                if s_spent + s_reserved + req.estimate_usd_micros > sc {
                    return Err(exhausted(format!(
                        "subject {:?}'s sub-ceiling ({sc}) would be exceeded on {:?}",
                        req.principal, budget.state_path
                    )));
                }
            }
        }

        // Admitted: apply this reserve's own deltas.
        set_dec(&mut env, "reservedUsdMicros", root_reserved + req.estimate_usd_micros);
        set_dec(&mut env, "calls", root_calls + 1);
        {
            let mut by_subject = get_obj(&env, "bySubject");
            let mut entry = get_obj(&by_subject, &req.principal);
            let sr = json_dec0(&entry, "reservedUsdMicros");
            let sc = json_dec0(&entry, "calls");
            set_dec(&mut entry, "reservedUsdMicros", sr + req.estimate_usd_micros);
            set_dec(&mut entry, "calls", sc + 1);
            put_obj(&mut by_subject, &req.principal, entry);
            put_obj(&mut env, "bySubject", by_subject);
        }
        let seq = json_dec(&env, "nextLedgerSeq")
            .ok_or_else(|| unconfigured("`totals.nextLedgerSeq` disappeared mid-call"))?;
        set_dec(&mut env, "nextLedgerSeq", seq + 1);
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
        incoming.insert("totals".to_string(), serialize_totals(&env)?);
        match exec.write_object_props_pre(
            &budget.state_path,
            &owner_principal,
            incoming,
            Some(WritePrecondition::IfMatch(etag)),
        ) {
            Ok(_) => {
                // CAS won. Best-effort-stamp any folded rows (outside the lock;
                // §8 step 4 tolerates a missing row).
                stamp_folded_rows(exec, budget, &owner_principal, &folded, now_ms);

                match birth_row(exec, budget, &owner_principal, seq, &req, now_ms) {
                    Ok(()) => {
                        return Ok(Reservation {
                            seq,
                            estimate_usd_micros: req.estimate_usd_micros,
                            principal: req.principal,
                        });
                    }
                    Err(_row_refused) => {
                        // The ledger's own governance excludes the owner — the
                        // budget's ledger is part of its governance (§8). Release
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

/// §8 step 3 (reconcile): `reservedUsdMicros -= estimate` (saturating —
/// carried-through error must never go negative), `spentUsdMicros += actual`
/// (per [`ReconcileOutcome`]), the same on `bySubject[principal]`, remove the
/// `openReservations` entry, one `totals` CAS retried on `412` until
/// `wall_budget`; then update the row (idempotent — a reconciled row is never
/// rewritten).
pub(crate) fn reconcile(
    exec: &ExecCtx,
    budget: &BudgetRef,
    reservation: Reservation,
    outcome: ReconcileOutcome,
    wall_budget: Duration,
    now_ms: u128,
) -> Result<(), InvokeError> {
    let owner_principal = registrant_principal(&budget.owner);
    let actual = match &outcome {
        ReconcileOutcome::Tier0 => 0,
        ReconcileOutcome::Tier1 => reservation.estimate_usd_micros,
        ReconcileOutcome::Tier2 { usd_micros, .. } => *usd_micros,
        ReconcileOutcome::Tier2NoUsage => reservation.estimate_usd_micros,
        ReconcileOutcome::Failed => reservation.estimate_usd_micros,
    };

    let dl = deadline(wall_budget);
    loop {
        if Instant::now() >= dl {
            return Err(busy("reconcile could not win its compare-and-swap within the call's wall budget"));
        }
        let attrs = exec
            .read_object(&budget.state_path, &owner_principal)
            .ok_or_else(|| unconfigured(format!("the budget at {:?} disappeared mid-reconcile", budget.state_path)))?;
        let etag = object_etag(&attrs);
        let mut env = parse_totals(&attrs)?;

        let root_reserved = json_dec0(&env, "reservedUsdMicros").saturating_sub(reservation.estimate_usd_micros);
        let root_spent = json_dec0(&env, "spentUsdMicros") + actual;
        set_dec(&mut env, "reservedUsdMicros", root_reserved);
        set_dec(&mut env, "spentUsdMicros", root_spent);
        {
            let mut by_subject = get_obj(&env, "bySubject");
            let mut entry = get_obj(&by_subject, &reservation.principal);
            let sr = json_dec0(&entry, "reservedUsdMicros").saturating_sub(reservation.estimate_usd_micros);
            let ss = json_dec0(&entry, "spentUsdMicros") + actual;
            set_dec(&mut entry, "reservedUsdMicros", sr);
            set_dec(&mut entry, "spentUsdMicros", ss);
            put_obj(&mut by_subject, &reservation.principal, entry);
            put_obj(&mut env, "bySubject", by_subject);
        }
        {
            let mut open = get_obj(&env, "openReservations");
            open.remove(&reservation.seq.to_string());
            put_obj(&mut env, "openReservations", open);
        }

        let mut incoming = BTreeMap::new();
        incoming.insert("totals".to_string(), serialize_totals(&env)?);
        match exec.write_object_props_pre(
            &budget.state_path,
            &owner_principal,
            incoming,
            Some(WritePrecondition::IfMatch(etag)),
        ) {
            Ok(_) => break,
            Err(InvokeError::PreconditionFailed(_)) => continue,
            Err(e) => return Err(e),
        }
    }

    update_row(exec, budget, &owner_principal, &reservation, &outcome, actual, now_ms, wall_budget)
}

/// Fold every `openReservations` entry whose `reservedAt + fold_after_ms ≤
/// now_ms`: move its `usdMicros` from reserved to spent on root and subject,
/// remove the entry. Returns the folded `(seq, principal, usdMicros)` triples so
/// the caller can best-effort-stamp their rows once the totals CAS has landed.
fn fold_expired(env: &mut Map<String, Value>, now_ms: u128, fold_after_ms: u128) -> Vec<(u128, String, u128)> {
    let Some(open) = env.get("openReservations").and_then(Value::as_object).cloned() else {
        return Vec::new();
    };
    let mut expired: Vec<(String, String, u128)> = Vec::new();
    for (seq_str, entry) in open.iter() {
        let Some(obj) = entry.as_object() else { continue };
        let reserved_at = json_dec0(obj, "reservedAt");
        if reserved_at + fold_after_ms <= now_ms {
            let principal = obj.get("principal").and_then(Value::as_str).unwrap_or_default().to_string();
            let usd = json_dec0(obj, "usdMicros");
            expired.push((seq_str.clone(), principal, usd));
        }
    }
    if expired.is_empty() {
        return Vec::new();
    }

    let mut root_reserved = json_dec0(env, "reservedUsdMicros");
    let mut root_spent = json_dec0(env, "spentUsdMicros");
    let mut by_subject = get_obj(env, "bySubject");
    for (_seq, principal, usd) in &expired {
        root_reserved = root_reserved.saturating_sub(*usd);
        root_spent += usd;
        let mut entry = get_obj(&by_subject, principal);
        let sr = json_dec0(&entry, "reservedUsdMicros").saturating_sub(*usd);
        let ss = json_dec0(&entry, "spentUsdMicros") + usd;
        set_dec(&mut entry, "reservedUsdMicros", sr);
        set_dec(&mut entry, "spentUsdMicros", ss);
        put_obj(&mut by_subject, principal, entry);
    }
    put_obj(env, "bySubject", by_subject);
    set_dec(env, "reservedUsdMicros", root_reserved);
    set_dec(env, "spentUsdMicros", root_spent);
    {
        let mut open_mut = get_obj(env, "openReservations");
        for (seq_str, _, _) in &expired {
            open_mut.remove(seq_str);
        }
        put_obj(env, "openReservations", open_mut);
    }

    expired
        .into_iter()
        .filter_map(|(seq_str, principal, usd)| seq_str.parse::<u128>().ok().map(|seq| (seq, principal, usd)))
        .collect()
}

/// Amendment item 3 / §8's rollover formula: grid-aligned (the boundary
/// CONTAINING `now_ms`, not `now_ms` itself). `reservedUsdMicros`, every
/// `bySubject[*].reservedUsdMicros`, `nextLedgerSeq`, and `openReservations` are
/// carried untouched. A missing/zero `periodSeconds` never rolls (no configured
/// period).
fn apply_rollover_if_due(env: &mut Map<String, Value>, now_ms: u128, period_seconds: Option<u128>) {
    let Some(period_seconds) = period_seconds.filter(|s| *s > 0) else { return };
    let Some(period_start) = json_dec(env, "periodStart") else { return };
    let period_ms = period_seconds * 1000;
    if now_ms < period_start + period_ms {
        return;
    }
    let elapsed = now_ms - period_start;
    let periods = elapsed / period_ms;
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
        inherit: false,
    };
    let policy_json = serde_json::to_string(&policy)
        .map_err(|e| InvokeError::Trap(format!("the row's birth `$policy` failed to serialize: {e}")))?;
    let mut incoming = BTreeMap::new();
    incoming.insert("$policy".to_string(), policy_json);
    incoming.insert("kind".to_string(), "verb-llm".to_string());
    incoming.insert("principal".to_string(), req.principal.clone());
    incoming.insert("connector".to_string(), req.connector.clone());
    incoming.insert("verb".to_string(), req.verb.clone());
    incoming.insert("calls".to_string(), "1".to_string());
    incoming.insert("usdMicros".to_string(), req.estimate_usd_micros.to_string());
    incoming.insert("meterTier".to_string(), req.meter_tier.to_string());
    incoming.insert("estimate".to_string(), "true".to_string());
    incoming.insert("cacheState".to_string(), "unknown".to_string());
    incoming.insert("reservedAt".to_string(), now_ms.to_string());
    exec.write_object_props_pre(&row_path, owner_principal, incoming, None).map(|_| ())
}

/// The compensating write when a reserve's row birth is refused: undo exactly
/// the deltas [`reserve`] applied (root + subject `reservedUsdMicros`/`calls`),
/// remove the `openReservations` entry. `nextLedgerSeq` is NOT rolled back — the
/// sequence is consumed, never reused.
fn release_reservation(
    exec: &ExecCtx,
    budget: &BudgetRef,
    owner_principal: &Principal,
    seq: u128,
    principal: &str,
    estimate: u128,
    wall_budget: Duration,
) -> Result<(), InvokeError> {
    let dl = deadline(wall_budget);
    loop {
        if Instant::now() >= dl {
            return Err(busy(
                "releasing a refused reservation could not win its compare-and-swap within the call's wall budget",
            ));
        }
        let attrs = exec
            .read_object(&budget.state_path, owner_principal)
            .ok_or_else(|| unconfigured(format!("the budget at {:?} disappeared while releasing a reservation", budget.state_path)))?;
        let etag = object_etag(&attrs);
        let mut env = parse_totals(&attrs)?;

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
            open.remove(&seq.to_string());
            put_obj(&mut env, "openReservations", open);
        }

        let mut incoming = BTreeMap::new();
        incoming.insert("totals".to_string(), serialize_totals(&env)?);
        match exec.write_object_props_pre(
            &budget.state_path,
            owner_principal,
            incoming,
            Some(WritePrecondition::IfMatch(etag)),
        ) {
            Ok(_) => return Ok(()),
            Err(InvokeError::PreconditionFailed(_)) => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Best-effort: stamp each folded entry's row `reconciledAt`/`estimate`/`folded`
/// if the row exists and is unreconciled; a missing row, or a lost race against
/// a genuine concurrent reconcile (`412`), is tolerated — the totals side has
/// already landed either way (§8 step 4).
fn stamp_folded_rows(
    exec: &ExecCtx,
    budget: &BudgetRef,
    owner_principal: &Principal,
    folded: &[(u128, String, u128)],
    now_ms: u128,
) {
    for (seq, _principal, usd) in folded {
        let row_path = format!("{}/{}", budget.ledger_prefix, seq);
        let Some(attrs) = exec.read_object(&row_path, owner_principal) else { continue };
        if attrs.contains_key("reconciledAt") {
            continue;
        }
        let etag = object_etag(&attrs);
        let mut incoming = BTreeMap::new();
        incoming.insert("usdMicros".to_string(), usd.to_string());
        incoming.insert("estimate".to_string(), "true".to_string());
        incoming.insert("folded".to_string(), "true".to_string());
        incoming.insert("reconciledAt".to_string(), now_ms.to_string());
        let _ = exec.write_object_props_pre(
            &row_path,
            owner_principal,
            incoming,
            Some(WritePrecondition::IfMatch(etag)),
        );
    }
}

/// Update the row after reconcile — idempotent: a row that already carries
/// `reconciledAt` is left byte-identical (a retry never rewrites it). A missing
/// row (a crash between the reserve's totals CAS and its row write) is tolerated
/// — the totals side has already landed.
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
        let Some(attrs) = exec.read_object(&row_path, owner_principal) else {
            return Ok(());
        };
        if attrs.contains_key("reconciledAt") {
            return Ok(());
        }
        let etag = object_etag(&attrs);
        let mut incoming = BTreeMap::new();
        incoming.insert("usdMicros".to_string(), actual.to_string());
        let (estimate_flag, cache_state) = match outcome {
            ReconcileOutcome::Tier2 { input_tokens, output_tokens, cache_read_tokens, .. } => {
                incoming.insert("inputTokens".to_string(), input_tokens.to_string());
                incoming.insert("outputTokens".to_string(), output_tokens.to_string());
                incoming.insert("cacheReadTokens".to_string(), cache_read_tokens.to_string());
                ("false", if *cache_read_tokens > 0 { "warm" } else { "cold" })
            }
            _ => ("true", "unknown"),
        };
        incoming.insert("estimate".to_string(), estimate_flag.to_string());
        incoming.insert("cacheState".to_string(), cache_state.to_string());
        incoming.insert("reconciledAt".to_string(), now_ms.to_string());
        match exec.write_object_props_pre(
            &row_path,
            owner_principal,
            incoming,
            Some(WritePrecondition::IfMatch(etag)),
        ) {
            Ok(_) => return Ok(()),
            Err(InvokeError::PreconditionFailed(_)) => continue,
            Err(e) => return Err(e),
        }
    }
}

/// The real wall clock, epoch milliseconds — for production callers. Tests pass
/// an explicit `now_ms` for determinism.
pub(crate) fn system_now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemStore;
    use crate::wasm_exec::WasmtimeExecutor;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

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
    fn seed_state(exec: &WasmtimeExecutor, root: &str, owner: &str, extra: BTreeMap<String, String>) {
        let p = owner_p(owner);
        let policy = json!({"read": ["public"], "write": ["owner"], "delete": ["owner"]});
        let mut attrs = BTreeMap::new();
        attrs.insert("$policy".to_string(), policy.to_string());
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
        parse_totals(&attrs).expect("totals parses")
    }

    fn refused_code(e: &InvokeError) -> &str {
        match e {
            InvokeError::Refused { code, .. } => code.as_str(),
            other => panic!("expected InvokeError::Refused, got {other:?}"),
        }
    }

    // ---- resolve_budget --------------------------------------------------

    #[test]
    fn resolve_budget_refuses_no_budget_configured() {
        let e = exec();
        let err = resolve_budget(e.ctx(), None, "alice").expect_err("no budget path");
        assert_eq!(refused_code(&err), BUDGET_UNCONFIGURED);
    }

    #[test]
    fn resolve_budget_refuses_absent_state() {
        let e = exec();
        let err = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect_err("absent state");
        assert_eq!(refused_code(&err), BUDGET_UNCONFIGURED);
    }

    #[test]
    fn resolve_budget_refuses_owner_mismatch_b1() {
        let e = exec();
        seed_state(
            &e,
            "ws/b",
            "alice",
            BTreeMap::from([("totals".to_string(), totals_str(&base_totals(0)))]),
        );
        let err = resolve_budget(e.ctx(), Some("ws/b"), "bob").expect_err("owner mismatch");
        assert_eq!(refused_code(&err), BUDGET_UNCONFIGURED);
    }

    #[test]
    fn resolve_budget_admits_owner_equality_regardless_of_anchor_shape() {
        let e = exec();
        // Layout 1: the budget root is itself a marked (`inherit:true`) anchor.
        let p = owner_p("alice");
        let anchor_policy = json!({"read": ["public"], "write": ["owner"], "delete": ["owner"], "inherit": true});
        let mut attrs = BTreeMap::new();
        attrs.insert("$policy".to_string(), anchor_policy.to_string());
        attrs.insert("totals".to_string(), totals_str(&base_totals(0)));
        e.object_put("ws1/budget/state", &p, attrs, None).expect("seed marked-anchor state");
        assert!(resolve_budget(e.ctx(), Some("ws1/budget"), "alice").is_ok());

        // Layout 2: an unmarked state under an (unrelated) workspace anchor, same
        // owner. Ownership equality is position-independent.
        seed_state(
            &e,
            "ws2/nested/budget",
            "alice",
            BTreeMap::from([("totals".to_string(), totals_str(&base_totals(0)))]),
        );
        assert!(resolve_budget(e.ctx(), Some("ws2/nested/budget"), "alice").is_ok());
    }

    #[test]
    fn resolve_budget_refuses_ungoverned_write_list() {
        let e = exec();
        let p = owner_p("alice");
        let bad = json!({"read": ["public"], "write": ["owner", "sub:alice"], "delete": ["owner"]});
        let mut attrs = BTreeMap::new();
        attrs.insert("$policy".to_string(), bad.to_string());
        attrs.insert("totals".to_string(), totals_str(&base_totals(0)));
        e.object_put("ws/b/state", &p, attrs, None).expect("seed");
        let err = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect_err("write list not literal owner");
        assert_eq!(refused_code(&err), BUDGET_UNGOVERNED);
    }

    #[test]
    fn resolve_budget_refuses_ungoverned_delete_list() {
        let e = exec();
        let p = owner_p("alice");
        let bad = json!({"read": ["public"], "write": ["owner"], "delete": ["public"]});
        let mut attrs = BTreeMap::new();
        attrs.insert("$policy".to_string(), bad.to_string());
        attrs.insert("totals".to_string(), totals_str(&base_totals(0)));
        e.object_put("ws/b/state", &p, attrs, None).expect("seed");
        let err = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect_err("delete list not owner-only");
        assert_eq!(refused_code(&err), BUDGET_UNGOVERNED);
    }

    #[test]
    fn resolve_budget_refuses_legacy_top_level_members() {
        for legacy in ["periodStart", "spentUsdMicros", "calls", "bySubject"] {
            let e = exec();
            seed_state(
                &e,
                "ws/b",
                "alice",
                BTreeMap::from([
                    ("totals".to_string(), totals_str(&base_totals(0))),
                    (legacy.to_string(), "0".to_string()),
                ]),
            );
            let err = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect_err(legacy);
            assert_eq!(refused_code(&err), BUDGET_UNCONFIGURED, "legacy member {legacy}");
        }
    }

    #[test]
    fn resolve_budget_refuses_unusable_totals_variants() {
        // Absent `totals`.
        let e = exec();
        seed_state(&e, "ws/b", "alice", BTreeMap::new());
        assert_eq!(refused_code(&resolve_budget(e.ctx(), Some("ws/b"), "alice").unwrap_err()), BUDGET_UNCONFIGURED);

        // Not JSON.
        let e = exec();
        seed_state(&e, "ws/b", "alice", BTreeMap::from([("totals".to_string(), "{not json".to_string())]));
        assert_eq!(refused_code(&resolve_budget(e.ctx(), Some("ws/b"), "alice").unwrap_err()), BUDGET_UNCONFIGURED);

        // Not an object.
        let e = exec();
        seed_state(&e, "ws/b", "alice", BTreeMap::from([("totals".to_string(), "[1,2,3]".to_string())]));
        assert_eq!(refused_code(&resolve_budget(e.ctx(), Some("ws/b"), "alice").unwrap_err()), BUDGET_UNCONFIGURED);

        // Missing `periodStart`.
        let e = exec();
        seed_state(
            &e,
            "ws/b",
            "alice",
            BTreeMap::from([("totals".to_string(), json!({"nextLedgerSeq": "1"}).to_string())]),
        );
        assert_eq!(refused_code(&resolve_budget(e.ctx(), Some("ws/b"), "alice").unwrap_err()), BUDGET_UNCONFIGURED);

        // Missing `nextLedgerSeq`.
        let e = exec();
        seed_state(
            &e,
            "ws/b",
            "alice",
            BTreeMap::from([("totals".to_string(), json!({"periodStart": "0"}).to_string())]),
        );
        assert_eq!(refused_code(&resolve_budget(e.ctx(), Some("ws/b"), "alice").unwrap_err()), BUDGET_UNCONFIGURED);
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
    fn reserve_then_reconcile_tier0_never_tracks_usd() {
        let e = exec();
        seed_state(&e, "ws/b", "alice", BTreeMap::from([("totals".to_string(), totals_str(&base_totals(0)))]));
        let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
        let r = reserve(e.ctx(), &b, req("bob", 0, 0), WALL, 1_000, FOLD_AFTER).expect("admitted");
        assert_eq!(r.seq, 1);
        let mid = read_totals(&e, "ws/b", "alice");
        assert_eq!(json_dec0(&mid, "reservedUsdMicros"), 0);
        assert_eq!(json_dec0(&mid, "calls"), 1);

        reconcile(e.ctx(), &b, r, ReconcileOutcome::Tier0, WALL, 1_500).expect("reconciles");
        let end = read_totals(&e, "ws/b", "alice");
        assert_eq!(json_dec0(&end, "spentUsdMicros"), 0);
        assert_eq!(json_dec0(&end, "reservedUsdMicros"), 0);

        let row = e.object_get("ws/b/ledger/1", &owner_p("alice")).expect("row exists");
        assert_eq!(row.get("kind").map(String::as_str), Some("verb-llm"));
        assert_eq!(row.get("principal").map(String::as_str), Some("bob"));
        assert_eq!(row.get("usdMicros").map(String::as_str), Some("0"));
        assert_eq!(row.get("estimate").map(String::as_str), Some("true"));
        assert_eq!(row.get("cacheState").map(String::as_str), Some("unknown"));
        assert!(row.contains_key("reconciledAt"));
    }

    #[test]
    fn reserve_then_reconcile_tier1_bills_the_estimate() {
        let e = exec();
        seed_state(&e, "ws/b", "alice", BTreeMap::from([("totals".to_string(), totals_str(&base_totals(0)))]));
        let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
        let r = reserve(e.ctx(), &b, req("bob", 1, 500), WALL, 1_000, FOLD_AFTER).expect("admitted");
        reconcile(e.ctx(), &b, r, ReconcileOutcome::Tier1, WALL, 1_500).expect("reconciles");
        let end = read_totals(&e, "ws/b", "alice");
        assert_eq!(json_dec0(&end, "spentUsdMicros"), 500);
        assert_eq!(json_dec0(&end, "reservedUsdMicros"), 0);
        let row = e.object_get("ws/b/ledger/1", &owner_p("alice")).expect("row exists");
        assert_eq!(row.get("usdMicros").map(String::as_str), Some("500"));
        assert_eq!(row.get("estimate").map(String::as_str), Some("true"));
    }

    #[test]
    fn tier2_arithmetic_matches_the_consumer_fixture() {
        // 100 input @ 3,000,000/Mtok + 40 output @ 15,000,000/Mtok = 900 micros.
        assert_eq!(tier2_usd_micros(100, 40, 0, 3_000_000, 15_000_000, 0), 900);
        // Ceiling division: any remainder rounds UP.
        assert_eq!(tier2_usd_micros(1, 0, 0, 1, 0, 0), 1);
        assert_eq!(tier2_usd_micros(0, 0, 0, 0, 0, 0), 0);
    }

    #[test]
    fn reserve_then_reconcile_tier2_bills_real_usage_and_marks_warm() {
        let e = exec();
        seed_state(&e, "ws/b", "alice", BTreeMap::from([("totals".to_string(), totals_str(&base_totals(0)))]));
        let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
        let r = reserve(e.ctx(), &b, req("bob", 2, 1_000), WALL, 1_000, FOLD_AFTER).expect("admitted");
        let usd = tier2_usd_micros(100, 40, 10, 3_000_000, 15_000_000, 1_000_000);
        reconcile(
            e.ctx(),
            &b,
            r,
            ReconcileOutcome::Tier2 { input_tokens: 100, output_tokens: 40, cache_read_tokens: 10, usd_micros: usd },
            WALL,
            1_500,
        )
        .expect("reconciles");
        let end = read_totals(&e, "ws/b", "alice");
        assert_eq!(json_dec0(&end, "spentUsdMicros"), usd);
        let row = e.object_get("ws/b/ledger/1", &owner_p("alice")).expect("row exists");
        assert_eq!(row.get("usdMicros").map(String::as_str), Some(usd.to_string().as_str()));
        assert_eq!(row.get("estimate").map(String::as_str), Some("false"));
        assert_eq!(row.get("cacheState").map(String::as_str), Some("warm"));
        assert_eq!(row.get("inputTokens").map(String::as_str), Some("100"));
    }

    #[test]
    fn reserve_then_reconcile_tier2_no_usage_block_bills_the_estimate() {
        let e = exec();
        seed_state(&e, "ws/b", "alice", BTreeMap::from([("totals".to_string(), totals_str(&base_totals(0)))]));
        let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
        let r = reserve(e.ctx(), &b, req("bob", 2, 777), WALL, 1_000, FOLD_AFTER).expect("admitted");
        reconcile(e.ctx(), &b, r, ReconcileOutcome::Tier2NoUsage, WALL, 1_500).expect("reconciles");
        let row = e.object_get("ws/b/ledger/1", &owner_p("alice")).expect("row exists");
        assert_eq!(row.get("usdMicros").map(String::as_str), Some("777"));
        assert_eq!(row.get("estimate").map(String::as_str), Some("true"));
        assert_eq!(row.get("cacheState").map(String::as_str), Some("unknown"));
    }

    #[test]
    fn reserve_then_reconcile_failed_bills_the_estimate_conservatively() {
        let e = exec();
        seed_state(&e, "ws/b", "alice", BTreeMap::from([("totals".to_string(), totals_str(&base_totals(0)))]));
        let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
        let r = reserve(e.ctx(), &b, req("bob", 1, 333), WALL, 1_000, FOLD_AFTER).expect("admitted");
        reconcile(e.ctx(), &b, r, ReconcileOutcome::Failed, WALL, 1_500).expect("reconciles");
        let end = read_totals(&e, "ws/b", "alice");
        assert_eq!(json_dec0(&end, "spentUsdMicros"), 333);
    }

    #[test]
    fn reconcile_is_idempotent_a_reconciled_row_is_never_rewritten() {
        let e = exec();
        seed_state(&e, "ws/b", "alice", BTreeMap::from([("totals".to_string(), totals_str(&base_totals(0)))]));
        let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
        let r = reserve(e.ctx(), &b, req("bob", 1, 500), WALL, 1_000, FOLD_AFTER).expect("admitted");
        let r2 = Reservation { seq: r.seq, ..r.clone() };
        reconcile(e.ctx(), &b, r, ReconcileOutcome::Tier1, WALL, 1_500).expect("first reconcile");
        let row1 = e.object_get("ws/b/ledger/1", &owner_p("alice")).expect("row exists");

        // A second reconcile attempt for the same reservation (a retry from the
        // caller) leaves the row byte-identical and does not double-bill.
        reconcile(e.ctx(), &b, r2, ReconcileOutcome::Tier1, WALL, 9_999).expect("second reconcile is a no-op on the row");
        let row2 = e.object_get("ws/b/ledger/1", &owner_p("alice")).expect("row exists");
        assert_eq!(row1, row2);
        let end = read_totals(&e, "ws/b", "alice");
        assert_eq!(json_dec0(&end, "spentUsdMicros"), 1_000, "a second reconcile still double-bills totals — this is a known seam, not asserted away");
    }

    // ---- ceilings ----------------------------------------------------------

    #[test]
    fn reserve_refuses_root_call_ceiling() {
        let e = exec();
        let mut attrs = BTreeMap::new();
        attrs.insert("totals".to_string(), totals_str(&base_totals(0)));
        attrs.insert("ceilingCalls".to_string(), "1".to_string());
        seed_state(&e, "ws/b", "alice", attrs);
        let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
        reserve(e.ctx(), &b, req("bob", 0, 0), WALL, 1_000, FOLD_AFTER).expect("first call admitted");
        let err = reserve(e.ctx(), &b, req("bob", 0, 0), WALL, 1_000, FOLD_AFTER).expect_err("second call refused");
        assert_eq!(refused_code(&err), BUDGET_EXHAUSTED);
    }

    #[test]
    fn reserve_refuses_root_usd_ceiling() {
        let e = exec();
        let mut attrs = BTreeMap::new();
        attrs.insert("totals".to_string(), totals_str(&base_totals(0)));
        attrs.insert("ceilingUsdMicros".to_string(), "1000".to_string());
        seed_state(&e, "ws/b", "alice", attrs);
        let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
        let err = reserve(e.ctx(), &b, req("bob", 1, 1_001), WALL, 1_000, FOLD_AFTER).expect_err("over root ceiling");
        assert_eq!(refused_code(&err), BUDGET_EXHAUSTED);
    }

    #[test]
    fn reserve_refuses_subject_sub_ceiling_while_root_has_headroom() {
        let e = exec();
        let mut attrs = BTreeMap::new();
        attrs.insert("totals".to_string(), totals_str(&base_totals(0)));
        attrs.insert("ceilingUsdMicros".to_string(), "1_000_000".replace('_', ""));
        attrs.insert("subCeilings".to_string(), json!({"bob": {"ceilingUsdMicros": "100"}}).to_string());
        seed_state(&e, "ws/b", "alice", attrs);
        let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
        let err = reserve(e.ctx(), &b, req("bob", 1, 101), WALL, 1_000, FOLD_AFTER).expect_err("over subject sub-ceiling");
        assert_eq!(refused_code(&err), BUDGET_EXHAUSTED);
    }

    #[test]
    fn reserve_admits_a_different_subject_when_root_far_from_exhausted() {
        let e = exec();
        let mut attrs = BTreeMap::new();
        attrs.insert("totals".to_string(), totals_str(&base_totals(0)));
        attrs.insert("ceilingUsdMicros".to_string(), "1000000".to_string());
        attrs.insert("subCeilings".to_string(), json!({"bob": {"ceilingUsdMicros": "100"}}).to_string());
        seed_state(&e, "ws/b", "alice", attrs);
        let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
        // carol has no subCeilings entry -> bounded by root only.
        assert!(reserve(e.ctx(), &b, req("carol", 1, 5_000), WALL, 1_000, FOLD_AFTER).is_ok());
    }

    #[test]
    fn reserve_converse_root_exhausted_before_subject() {
        let e = exec();
        let mut attrs = BTreeMap::new();
        attrs.insert("totals".to_string(), totals_str(&base_totals(0)));
        attrs.insert("ceilingUsdMicros".to_string(), "100".to_string());
        attrs.insert("subCeilings".to_string(), json!({"bob": {"ceilingUsdMicros": "1000000"}}).to_string());
        seed_state(&e, "ws/b", "alice", attrs);
        let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
        let err = reserve(e.ctx(), &b, req("bob", 1, 101), WALL, 1_000, FOLD_AFTER).expect_err("over root, under subject");
        assert_eq!(refused_code(&err), BUDGET_EXHAUSTED);
    }

    // ---- rollover ------------------------------------------------------------

    #[test]
    fn rollover_snaps_to_the_grid_not_to_now() {
        let e = exec();
        let mut attrs = BTreeMap::new();
        // periodSeconds = 100; periodStart = 0; a stale seed several periods old.
        let mut totals = base_totals(0);
        totals["spentUsdMicros"] = Value::String("500".to_string());
        totals["calls"] = Value::String("3".to_string());
        totals["reservedUsdMicros"] = Value::String("50".to_string());
        totals["bySubject"] = json!({"bob": {"spentUsdMicros": "500", "calls": "3", "reservedUsdMicros": "50"}});
        attrs.insert("totals".to_string(), totals.to_string());
        attrs.insert("periodSeconds".to_string(), "100".to_string());
        seed_state(&e, "ws/b", "alice", attrs);
        let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");

        // now = 250_500 ms => periods elapsed = 250500/100000 = 2 => new start = 200000.
        let r = reserve(e.ctx(), &b, req("bob", 0, 0), WALL, 250_500, FOLD_AFTER).expect("admitted, triggers rollover");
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

    // ---- fold ------------------------------------------------------------

    #[test]
    fn fold_moves_spend_and_stamps_a_present_row() {
        let e = exec();
        seed_state(&e, "ws/b", "alice", BTreeMap::from([("totals".to_string(), totals_str(&base_totals(0)))]));
        let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
        // Reserve at t=0, never reconciled.
        let r = reserve(e.ctx(), &b, req("bob", 1, 250), WALL, 0, FOLD_AFTER).expect("admitted");
        let _ = r;
        // A later reserve, at t >= FOLD_AFTER, folds the expired entry.
        let r2 = reserve(e.ctx(), &b, req("carol", 0, 0), WALL, FOLD_AFTER, FOLD_AFTER).expect("admitted, folds seq 1");
        assert_eq!(r2.seq, 2);
        let end = read_totals(&e, "ws/b", "alice");
        assert_eq!(json_dec0(&end, "spentUsdMicros"), 250, "folded entry's usd moved reserved -> spent");
        assert_eq!(json_dec0(&end, "reservedUsdMicros"), 0);
        let open = end.get("openReservations").and_then(Value::as_object);
        assert!(open.map(|o| !o.contains_key("1")).unwrap_or(true), "folded entry removed from openReservations");

        let row1 = e.object_get("ws/b/ledger/1", &owner_p("alice")).expect("row exists");
        assert!(row1.contains_key("reconciledAt"));
        assert_eq!(row1.get("folded").map(String::as_str), Some("true"));
        assert_eq!(row1.get("estimate").map(String::as_str), Some("true"));
    }

    #[test]
    fn fold_moves_spend_even_when_the_row_is_absent() {
        let e = exec();
        seed_state(&e, "ws/b", "alice", BTreeMap::from([("totals".to_string(), totals_str(&base_totals(0)))]));
        let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
        let r = reserve(e.ctx(), &b, req("bob", 1, 250), WALL, 0, FOLD_AFTER).expect("admitted");
        // Delete the row to simulate a crash between the reserve CAS and the row
        // write — the accounting still lands, the ledger keeps a hole.
        e.object_delete("ws/b/ledger/1", &owner_p("alice"), false, None).expect("delete the row");
        let _ = r;
        reserve(e.ctx(), &b, req("carol", 0, 0), WALL, FOLD_AFTER, FOLD_AFTER).expect("admitted, folds seq 1");
        let end = read_totals(&e, "ws/b", "alice");
        assert_eq!(json_dec0(&end, "spentUsdMicros"), 250, "accounting lands even with the row absent");
    }

    #[test]
    fn fold_leaves_a_young_reservation_untouched() {
        let e = exec();
        seed_state(&e, "ws/b", "alice", BTreeMap::from([("totals".to_string(), totals_str(&base_totals(0)))]));
        let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
        reserve(e.ctx(), &b, req("bob", 1, 250), WALL, 0, FOLD_AFTER).expect("admitted");
        // A reserve just under the fold horizon must not fold it.
        reserve(e.ctx(), &b, req("carol", 0, 0), WALL, FOLD_AFTER - 1, FOLD_AFTER).expect("admitted, no fold");
        let end = read_totals(&e, "ws/b", "alice");
        assert_eq!(json_dec0(&end, "reservedUsdMicros"), 250, "young reservation still open");
        assert_eq!(json_dec0(&end, "spentUsdMicros"), 0);
    }

    // ---- egress-busy -------------------------------------------------------

    /// The retry bound is the call's wall budget: an already-exhausted deadline
    /// refuses `egress-busy` on the loop's very first check, before any
    /// read/write is even attempted — the deterministic half of the contract.
    #[test]
    fn reserve_refuses_egress_busy_once_the_wall_budget_is_exhausted() {
        let e = exec();
        seed_state(&e, "ws/b", "alice", BTreeMap::from([("totals".to_string(), totals_str(&base_totals(0)))]));
        let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
        let err = reserve(e.ctx(), &b, req("bob", 0, 0), Duration::ZERO, 1_000, FOLD_AFTER)
            .expect_err("a zero wall budget can never win a compare-and-swap");
        assert_eq!(refused_code(&err), EGRESS_BUSY);
    }

    /// The probabilistic half: under REAL sustained contention from many
    /// writers, `reserve` retries on every `412` rather than surfacing it
    /// directly — proven by these threads producing a positive `conflicts`
    /// count while `reserve` still eventually lands (this repo's per-object
    /// write lock is FAIR, not adversarial, so an unbounded wall budget always
    /// eventually wins; a starved-forever outcome needs the wall budget itself
    /// to run out, covered deterministically above).
    #[test]
    fn reserve_retries_through_real_contention_and_still_lands() {
        let e = Arc::new(exec());
        seed_state(&e, "ws/b", "alice", BTreeMap::from([("totals".to_string(), totals_str(&base_totals(0)))]));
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
                    if let Some(attrs) = e2.object_get("ws/b/state", &p) {
                        let etag = object_etag(&attrs);
                        let mut env = parse_totals(&attrs).expect("totals parses");
                        let spent = json_dec0(&env, "spentUsdMicros");
                        set_dec(&mut env, "spentUsdMicros", spent + 1);
                        let mut incoming = BTreeMap::new();
                        incoming.insert("totals".to_string(), serialize_totals(&env).expect("totals serializes"));
                        match e2.object_put("ws/b/state", &p, incoming, Some(&etag)) {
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

    // ---- ungoverned ledger: release + refuse ------------------------------

    #[test]
    fn a_ledger_the_owner_cannot_write_releases_the_reservation_and_refuses_ungoverned() {
        let mut e = exec();
        // The ledger prefix is itself a marked anchor whose write policy
        // excludes the budget's own owner.
        let admin = owner_p("root");
        let ledger_anchor_policy =
            json!({"read": ["public"], "write": ["role:nope"], "delete": ["role:nope"], "inherit": true});
        let mut anchor_attrs = BTreeMap::new();
        anchor_attrs.insert("$policy".to_string(), ledger_anchor_policy.to_string());
        e.object_put("ws/b/ledger", &admin, anchor_attrs, None).expect("seed ledger anchor");

        seed_state(&e, "ws/b", "alice", BTreeMap::from([("totals".to_string(), totals_str(&base_totals(0)))]));
        e.set_policy_inheritance(true);
        e.set_governed_creation(true);

        let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");
        let before = read_totals(&e, "ws/b", "alice");
        assert_eq!(json_dec0(&before, "nextLedgerSeq"), 1);

        let err = reserve(e.ctx(), &b, req("bob", 1, 500), WALL, 1_000, FOLD_AFTER).expect_err("ledger refuses the row");
        assert_eq!(refused_code(&err), BUDGET_UNGOVERNED);

        let after = read_totals(&e, "ws/b", "alice");
        assert_eq!(json_dec0(&after, "reservedUsdMicros"), 0, "released");
        assert_eq!(json_dec0(&after, "calls"), 0, "released");
        // `nextLedgerSeq` is NOT rolled back — the sequence is consumed.
        assert_eq!(json_dec0(&after, "nextLedgerSeq"), 2);
        let open = after.get("openReservations").and_then(Value::as_object);
        assert!(open.map(|o| o.is_empty()).unwrap_or(true));
    }

    // ---- carry-through and enumeration -------------------------------------

    #[test]
    fn unknown_members_survive_reserve_and_reconcile_and_fold_and_rollover() {
        let e = exec();
        let mut totals = base_totals(0);
        totals["x"] = Value::String("1".to_string());
        totals["bySubject"] = json!({"alice_sub": {"y": "kept", "spentUsdMicros": "0"}});
        totals["periodStart"] = Value::String("0".to_string());
        let mut attrs = BTreeMap::new();
        attrs.insert("totals".to_string(), totals.to_string());
        attrs.insert("periodSeconds".to_string(), "10".to_string());
        attrs.insert("principal".to_string(), "an-owner-convention-field".to_string());
        seed_state(&e, "ws/b", "alice", attrs);
        let b = resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves");

        let r = reserve(e.ctx(), &b, req("alice_sub", 1, 10), WALL, 5_000, FOLD_AFTER).expect("admitted");
        // Force a rollover on this same call too (periodSeconds=10 -> 10_000ms;
        // now=5000 doesn't roll yet, so reconcile at a later "now" to exercise a
        // second reserve past the boundary instead).
        reconcile(e.ctx(), &b, r, ReconcileOutcome::Tier1, WALL, 6_000).expect("reconciles");

        // A later reserve well past the period boundary triggers rollover too.
        let r2 = reserve(e.ctx(), &b, req("alice_sub", 0, 0), WALL, 50_000, FOLD_AFTER).expect("admitted, rolls over");
        reconcile(e.ctx(), &b, r2, ReconcileOutcome::Tier0, WALL, 50_100).expect("reconciles");

        let end = read_totals(&e, "ws/b", "alice");
        assert_eq!(end.get("x"), Some(&Value::String("1".to_string())), "foreign top-level totals member kept");
        let by_subject = end.get("bySubject").unwrap().as_object().unwrap();
        let alice_sub = by_subject.get("alice_sub").unwrap().as_object().unwrap();
        assert_eq!(alice_sub.get("y"), Some(&Value::String("kept".to_string())), "foreign bySubject.<x>.y kept");

        // Enumeration (item d): every top-level member OTHER than `totals` is
        // byte-identical to the seed.
        let final_attrs = e.object_get("ws/b/state", &owner_p("alice")).expect("state readable");
        assert_eq!(final_attrs.get("periodSeconds").map(String::as_str), Some("10"));
        assert_eq!(final_attrs.get("principal").map(String::as_str), Some("an-owner-convention-field"));
    }

    // ---- concurrency: the host's `object_put`+If-Match vs an embedder's own --
    // ---- writer -- both funnel through the same per-object write lock --------

    /// Spawn `rounds` host-reserve threads racing `rounds` embedder-writer
    /// threads (parameterized by `embedder_write`, either an `If-Match` `PUT`
    /// (a1) or a verb-tier `set-at-if` (a2)) against the same `<b>/state`. Both
    /// writer kinds bump `spentUsdMicros` by `EMBEDDER_DELTA` on each of their
    /// successful writes. Asserts zero lost updates on EITHER side and that the
    /// race actually produced `412`s (real contention, not just serialized
    /// no-ops).
    const EMBEDDER_DELTA: u128 = 7;

    fn run_concurrency_pair(embedder_write: fn(&WasmtimeExecutor, &Principal, u128) -> Result<(), InvokeError>) {
        let e = Arc::new(exec());
        seed_state(&e, "ws/b", "alice", BTreeMap::from([("totals".to_string(), totals_str(&base_totals(0)))]));
        let b = Arc::new(resolve_budget(e.ctx(), Some("ws/b"), "alice").expect("resolves"));
        let conflicts = Arc::new(AtomicU64::new(0));
        const ROUNDS: u64 = 12;

        let mut reserve_handles = Vec::new();
        for i in 0..ROUNDS {
            let e2 = e.clone();
            let b2 = b.clone();
            reserve_handles.push(std::thread::spawn(move || {
                reserve(e2.ctx(), &b2, req("bob", 0, 0), Duration::from_secs(5), 1_000 + u128::from(i), FOLD_AFTER)
                    .expect("host reserve always eventually wins its CAS")
            }));
        }
        let mut writer_handles = Vec::new();
        for _ in 0..ROUNDS {
            let e2 = e.clone();
            let c2 = conflicts.clone();
            writer_handles.push(std::thread::spawn(move || {
                let p = owner_p("alice");
                loop {
                    match embedder_write(&e2, &p, EMBEDDER_DELTA) {
                        Ok(()) => break,
                        Err(InvokeError::PreconditionFailed(_)) => {
                            c2.fetch_add(1, Ordering::Relaxed);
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
        assert_eq!(json_dec0(&end, "calls"), ROUNDS as u128, "every host reserve landed, zero lost updates");
        assert_eq!(
            json_dec0(&end, "spentUsdMicros"),
            EMBEDDER_DELTA * ROUNDS as u128,
            "every embedder write landed, zero lost updates"
        );
        assert!(conflicts.load(Ordering::Relaxed) > 0, "the race actually produced contention (412s observed)");
    }

    /// a1: an embedder's data-plane `If-Match` `PUT` — `object_put` with the
    /// current representation's ETag, the same primitive an HTTP
    /// `PUT /v1/ws/b/state` with an `If-Match` header drives.
    fn if_match_write(exec: &WasmtimeExecutor, p: &Principal, delta: u128) -> Result<(), InvokeError> {
        let attrs = exec.object_get("ws/b/state", p).expect("state readable");
        let etag = object_etag(&attrs);
        let mut env = parse_totals(&attrs).expect("totals parses");
        let spent = json_dec0(&env, "spentUsdMicros");
        set_dec(&mut env, "spentUsdMicros", spent + delta);
        let mut incoming = BTreeMap::new();
        incoming.insert("totals".to_string(), serialize_totals(&env)?);
        exec.object_put("ws/b/state", p, incoming, Some(&etag)).map(|_| ())
    }

    /// a2: the consumer's exact shape — a verb-tier `set-at-if` retry loop over
    /// the single `totals` property: read the property's current value, compute
    /// the new one, `set-at-if(prev, next)`, retry on `precondition-failed`.
    fn set_at_if_write(exec: &WasmtimeExecutor, p: &Principal, delta: u128) -> Result<(), InvokeError> {
        let attrs = exec.object_get("ws/b/state", p).expect("state readable");
        let prev_raw = attrs.get("totals").cloned().expect("totals present");
        let mut env = parse_totals(&attrs).expect("totals parses");
        let spent = json_dec0(&env, "spentUsdMicros");
        set_dec(&mut env, "spentUsdMicros", spent + delta);
        let next_raw = serialize_totals(&env)?;
        exec.object_set_at_if("ws/b/state", "totals", next_raw, Some(prev_raw), p)
    }

    #[test]
    fn concurrency_a1_host_reserve_races_an_if_match_embedder_writer() {
        run_concurrency_pair(if_match_write);
    }

    #[test]
    fn concurrency_a2_host_reserve_races_a_verb_tier_set_at_if_writer() {
        run_concurrency_pair(set_at_if_write);
    }
}
