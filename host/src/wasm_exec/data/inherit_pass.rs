//! The one walk over an object's ancestors that resolves what a read inherits (ADR-0031, ADR-0112 A1) under the
//! policy inherited from them (ADR-0062): nearest first, each ancestor read and parsed once, one record held.
//!
//! A holder with no `$policy` of its own is judged by the nearest marked anchor above it, which the walk reaches
//! later. Meanwhile the pass keeps that value beside the nearest one already admitted below the anchor, and
//! counts the two outcomes apart, so a value the verdict hides never causes a refusal. With no anchor above, the
//! holder, like the object read, is judged by what the nearest ancestor that stores a `$policy` hands down
//! (ADR-0226). With folder rules off, the signed-in owner of the object or of a holder needs no walk for it.

use super::*;
use crate::policy::ObjectPolicy;
use serde_json::Value;
use std::rc::Rc;

/// Most parsed bytes of inherited values and used defaults one read returns.
const MAX_INHERITED_PARSED_BYTES: usize = 32 << 20;

const TOO_LARGE_DETAIL: &str = "the values this object inherits are too large to return together";

fn value_bound() -> usize {
    #[cfg(test)]
    if let Some(bytes) = inherit_test_hooks::limit_override() {
        return bytes;
    }
    MAX_INHERITED_PARSED_BYTES
}

/// Why a pass answered nothing.
pub(super) enum PassError {
    /// What the pass would return is past the bound.
    TooLarge,
    Failed(InvokeError),
}

impl From<InvokeError> for PassError {
    fn from(e: InvokeError) -> Self {
        Self::Failed(e)
    }
}

impl From<PassError> for InvokeError {
    fn from(e: PassError) -> Self {
        match e {
            PassError::TooLarge => Self::Refused { code: "memory-limit".into(), detail: TOO_LARGE_DETAIL.into() },
            PassError::Failed(e) => e,
        }
    }
}

/// Whether a pass bounds the values it returns.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Keep {
    /// Returns them, refusing past [`MAX_INHERITED_PARSED_BYTES`].
    Bounded,
    /// Returns them all, and counts none: a listing or query row, the one value a bound verb asks for, or
    /// names alone.
    Unbounded,
}

/// What a read keeps of the members it admits. It never changes which members are admitted.
#[derive(Clone, Copy)]
pub(super) enum Projection<'a> {
    All,
    /// Every name, each value `null`.
    Names,
    /// The `returned` members, and `filter`'s until the filter has been applied.
    Only {
        returned: &'a std::collections::BTreeSet<String>,
        filter: Option<&'a str>,
    },
}

impl Projection<'_> {
    /// Whether an admitted member of this name is in the answer.
    pub(super) fn lists(&self, name: &str) -> bool {
        match self {
            Self::All | Self::Names => true,
            Self::Only { returned, filter } => returned.contains(name) || *filter == Some(name),
        }
    }

    /// What is kept of a listed member's value.
    pub(super) fn keep_value(&self, value: &Value) -> Value {
        if matches!(self, Self::Names) {
            Value::Null
        } else {
            value.clone()
        }
    }

    /// Drops the member kept for the filter alone.
    pub(super) fn after_filter(&self, members: &mut crate::store::Attrs) {
        if let Self::Only { returned, filter: Some(key) } = self {
            if !returned.contains(*key) {
                members.remove(*key);
            }
        }
    }
}

/// Inherited values by name, each with the path of its holder.
type ByName = BTreeMap<String, (String, Value)>;

/// One read's question to the pass.
pub(super) struct Ask<'a> {
    pub(super) path: &'a str,
    pub(super) principal: &'a Principal,
    pub(super) held: Held<'a>,
    pub(super) keep: Keep,
    pub(super) project: Projection<'a>,
    /// The object's attributes, when the read is also gated by its `$policy.read`.
    pub(super) gate: Option<&'a crate::store::Attrs>,
    /// The object's attributes and the owner its rules see, when a property no holder supplies takes its
    /// default.
    pub(super) defaults: Option<(&'a crate::store::Attrs, &'a str)>,
}

pub(super) enum Pass {
    /// The object's gate refused; `unresolvable` when no governing policy could be established.
    Denied { unresolvable: bool },
    /// In the order the properties were asked for; one nothing supplies is absent. `hidden` names each property
    /// whose nearest value `principal` may not read, or with no holder whose default they may not.
    Admitted { members: Vec<Member>, hidden: Vec<Withheld> },
}

pub(super) struct Member {
    pub(super) name: String,
    pub(super) value: Value,
    /// The ancestor that supplied it; `None` for a default.
    pub(super) holder: Option<String>,
}

struct Found {
    holder: String,
    /// `None` once no total that counts it still fits.
    value: Option<Value>,
    size: usize,
}

/// One way a slot can be filled if no anchor is found: a holder with no `$policy`, or one farther out that
/// stands in for it.
struct Stand {
    who: Who,
    /// The owner of the holder with no `$policy`.
    owner: String,
    /// Whether the reader may read it then; `None` until the walk meets the `$policy` above it, or ends.
    readable: Option<bool>,
}

enum Who {
    /// The slot's `undecided`.
    Near,
    /// The slot's `fallback`.
    Fallback,
    Farther(Found),
}

/// Holders of one kind below the same `$policy` get the same verdict.
fn owner_kind(owner: &str, principal: &Principal) -> u8 {
    match owner {
        o if principal.subject.as_deref() == Some(o) => 0,
        "anonymous" => 1,
        _ => 2,
    }
}

#[derive(Default)]
struct Slot {
    settled: Option<Found>,
    /// The nearest holder still waiting for an anchor above it.
    undecided: Option<Found>,
    /// The nearest holder farther than `undecided` admitted by its own `$policy`, for when that one is refused.
    fallback: Option<Found>,
    /// The nearest holder refused to the reader, unless a nearer one supplies the value.
    hidden: Option<String>,
    /// With `undecided`, what may fill the slot if no anchor is found, nearest first.
    unanchored: Vec<Stand>,
}

impl Slot {
    /// Notes a refused holder. One beyond an undecided holder does not matter: that one is nearer, whichever way
    /// its verdict goes.
    fn hide(&mut self, holder: &str) {
        if self.undecided.is_none() && self.hidden.is_none() {
            self.hidden = Some(holder.to_string());
        }
    }

    fn wants_holder(&self) -> bool {
        self.settled.is_none() && self.fallback.is_none()
    }

    fn awaits_policy(&self) -> bool {
        self.unanchored.iter().any(|s| s.readable.is_none())
    }

    /// Whether some entry is readable, so that no farther holder can stand in.
    fn unanchored_filled(&self) -> bool {
        self.unanchored.iter().any(|s| s.readable == Some(true))
    }

    /// Judges every entry still waiting for the `$policy` above it, then drops those that can no longer win.
    fn close(&mut self, readable: impl Fn(&str) -> bool) {
        for stand in &mut self.unanchored {
            if stand.readable.is_none() {
                stand.readable = Some(readable(&stand.owner));
            }
        }
        if let Some(first) = self.unanchored.iter().position(|s| s.readable == Some(true)) {
            self.unanchored.truncate(first + 1);
        }
        let mut near = true;
        self.unanchored.retain(|s| std::mem::replace(&mut near, false) || s.readable != Some(false));
    }

    /// Fills an undecided slot as it stands with no anchor above it.
    fn settle_unanchored(&mut self, readable: impl Fn(&str) -> bool) {
        if self.undecided.is_none() {
            return;
        }
        self.close(readable);
        let Some(near) = self.undecided.take() else { return };
        let winner = self.unanchored.drain(..).find(|s| s.readable == Some(true)).map(|s| s.who);
        let fallback = self.fallback.take();
        match winner {
            Some(Who::Near) => self.settled = Some(near),
            Some(Who::Fallback) => {
                self.hide(&near.holder);
                self.settled = fallback;
            }
            Some(Who::Farther(found)) => {
                self.hide(&near.holder);
                self.settled = Some(found);
            }
            None => self.hide(&near.holder),
        }
    }
}

/// The total of what is settled, once nothing waits for a verdict.
fn settled_total(slots: &[Slot], bound: usize) -> Total {
    let mut total = Total::default();
    for found in slots.iter().filter_map(|s| s.settled.as_ref()) {
        total.add(found.size, bound);
        total.over |= found.value.is_none();
    }
    total
}

#[derive(Clone, Copy, Default)]
struct Total {
    bytes: usize,
    over: bool,
}

impl Total {
    /// Counts `size` more and says whether the total still holds it.
    fn add(&mut self, size: usize, bound: usize) -> bool {
        match self.bytes.checked_add(size) {
            Some(sum) if !self.over && sum <= bound => self.bytes = sum,
            _ => self.over = true,
        }
        !self.over
    }
}

/// One total for each way the pending verdict can go; with none pending they are equal.
#[derive(Default)]
struct Totals {
    /// Settled and undecided values.
    admitted: Total,
    /// Settled and fallback values.
    refused: Total,
}

/// The read verdict of a policy over the record that supplied it: a holder's own, or an anchor's.
fn judge(policy: &ObjectPolicy, record: &crate::store::Attrs, principal: &Principal) -> bool {
    policy.allows_read_ctx(principal, record.str_of("$owner").unwrap_or("anonymous"), Some(record))
}

fn parse_policy(record: &crate::store::Attrs) -> Option<Rc<ObjectPolicy>> {
    let raw = record.get("$policy")?.as_str()?;
    crate::store::parse_object_policy(raw).map(|r| Rc::new(r.to_policy()))
}

/// Condition 1 for a holder its own record judges; `None` for one with no `$policy`, which what is above it
/// judges, unless `owned` says its owner is reading. `parsed` is the record's `$policy` when the read already
/// parsed it.
fn holder_verdict(
    attrs: &crate::store::Attrs,
    parsed: Option<Rc<ObjectPolicy>>,
    principal: &Principal,
    owned: bool,
) -> Option<bool> {
    let allowed = if attrs.get("$owner").is_some_and(|v| !v.is_string()) {
        false
    } else if attrs.contains_key("$policy") {
        parsed.or_else(|| parse_policy(attrs)).is_some_and(|p| judge(&p, attrs, principal))
    } else if owned {
        true
    } else {
        return None;
    };
    verdict_span(allowed);
    Some(allowed)
}

/// One `restact.policy` span per verdict (ADR-0100 D4).
fn verdict_span(allowed: bool) {
    let span = crate::telemetry::facade::policy_span();
    let _entered = span.enter();
    if allowed {
        crate::telemetry::facade::record_policy_allow(&span);
    } else {
        crate::telemetry::facade::record_policy_deny(&span, crate::telemetry::facade::PolicyDenyReason::Policy);
    }
}

/// Applies one verdict to the object and to every undecided holder in `slots`: an anchor's, or, with no holder
/// in them, the object's own where no anchor decides. Returns the refusal when it closes the object.
fn shared_verdict(
    gate: Option<&crate::store::Attrs>,
    allowed: bool,
    malformed: bool,
    slots: &mut [Slot],
    totals: &mut Totals,
) -> Option<Pass> {
    // ADR-0136 D6: an object whose own `$owner` is not a string has no resolvable policy.
    let unresolvable = malformed || gate.is_some_and(|a| a.get("$owner").is_some_and(|v| !v.is_string()));
    let closed = gate.is_some() && (unresolvable || !allowed);
    verdict_span(allowed && !closed);
    if closed {
        return Some(Pass::Denied { unresolvable });
    }
    for slot in slots {
        if let Some(found) = slot.undecided.take() {
            if allowed {
                slot.settled = Some(found);
            } else {
                slot.hide(&found.holder);
                slot.settled = slot.fallback.take();
            }
            slot.fallback = None;
            slot.unanchored.clear();
        }
    }
    if allowed {
        totals.refused = totals.admitted;
    } else {
        totals.admitted = totals.refused;
    }
    None
}

impl ExecCtx {
    /// Resolves `wanted`, inheritable properties the object does not store, for one read: each takes the nearest
    /// ancestor value `principal` could read on that ancestor (ADR-0112 A1), else its default when asked for.
    ///
    /// A store fault is `Unavailable`: the walk never continues past it to a farther holder, whose value would
    /// be the wrong answer. Past the bound it is [`PassError::TooLarge`], which as a read's error is
    /// `memory-limit`; only what it returns counts.
    pub(super) fn inherit_pass(&self, ask: Ask<'_>, wanted: &[&PropertyRule]) -> std::result::Result<Pass, PassError> {
        let Ask { path, principal, held, keep, project, mut gate, defaults } = ask;
        // A secret reference's own lists are never filled in, so nothing is looked for either.
        let own_only = |r: &PropertyRule| {
            crate::secrets::is_mount_list_member(self.secrets_mount_pattern.as_deref(), path, r.name())
        };
        let narrowed: Vec<&PropertyRule>;
        let wanted = if wanted.iter().any(|r| own_only(r)) {
            narrowed = wanted.iter().copied().filter(|r| !own_only(r)).collect();
            &narrowed[..]
        } else {
            wanted
        };
        // An object's own `$policy`, or its owner where nothing above can matter, decides it without a walk.
        if let Some(attrs) = gate.filter(|a| a.contains_key("$policy") || self.owner_needs_no_walk(a, principal)) {
            let (allowed, effective) = self.object_read_gate(path, attrs, principal)?;
            if !allowed {
                return Ok(Pass::Denied { unresolvable: matches!(effective.source, PolicySource::Unresolvable) });
            }
            gate = None;
        }
        let bound = if keep == Keep::Bounded { value_bound() } else { usize::MAX };
        let size_of = |v: &Value| if keep == Keep::Bounded { crate::strict_json::parsed_size(v) } else { 0 };
        // A member the answer does not list keeps its name and holder, never its value.
        let kept = |name: &str, v: &Value| if project.lists(name) { project.keep_value(v) } else { Value::Null };
        let mut slots: Vec<Slot> = wanted.iter().map(|_| Slot::default()).collect();
        let mut totals = Totals::default();
        // Whether the object is read, and whether that cannot be told, if no anchor is found; `None` until the
        // walk meets the `$policy` above it.
        let mut gate_unanchored: Option<(bool, bool)> = None;
        let mut floor = ancestor_memo_floor(path);
        for ancestor in ancestor_paths(path) {
            let waiting = gate.is_some() || slots.iter().any(|s| s.undecided.is_some());
            if !waiting && !slots.iter().any(Slot::wants_holder) {
                break;
            }
            // The stored record is read even where the frame holds a buffer or a deletion: it still governs
            // (ADR-0208 D6), and a fault on it fails the read.
            let mut names: Vec<&str> =
                wanted.iter().zip(&slots).filter(|(_, s)| s.wants_holder()).map(|(r, _)| r.name()).collect();
            if (gate.is_some() && gate_unanchored.is_none()) || slots.iter().any(Slot::awaits_policy) {
                names.push("$policy");
            }
            let found = self.ancestor(&ancestor, &mut floor, Need::Holder(&names)).map_err(|e| {
                if !waiting {
                    return store_fault(&ancestor, "read", &e);
                }
                verdict_span(false);
                self.anchor_walk_refusal(path, &AnchorWalkError::Store(e.to_string()))
            })?;
            #[cfg(test)]
            let _live = inherit_test_hooks::LiveRecord::new();

            // The record as a governor of everything waiting below it.
            if waiting {
                let verdict = match &found.governance {
                    Governance::GovernsNothing => None,
                    Governance::Anchor(anchor) => {
                        let policy = found.policy.clone().or_else(|| parse_policy(anchor));
                        Some((policy.is_some_and(|p| judge(&p, anchor, principal)), false))
                    }
                    Governance::Malformed(why) => {
                        emit_fault_record(format!(
                            "policy anchor walk failed closed for '{}': {why}",
                            crate::egress::escape_field(path)
                        ));
                        Some((false, true))
                    }
                };
                if let Some((allowed, malformed)) = verdict {
                    if let Some(denied) = shared_verdict(gate.take(), allowed, malformed, &mut slots, &mut totals) {
                        return Ok(denied);
                    }
                }
            }

            // The record as the nearest `$policy` above what still waits for one.
            if ((gate.is_some() && gate_unanchored.is_none()) || slots.iter().any(Slot::awaits_policy))
                && found.record.as_deref().is_some_and(|r| r.contains_key("$policy"))
            {
                let handed = hand_down(ancestor.clone(), found.clone());
                if let Err(why) = &handed {
                    emit_fault_record(format!(
                        "policy anchor walk failed closed for '{}': {why}",
                        crate::egress::escape_field(path)
                    ));
                }
                let readable =
                    |owner: &str| handed.as_ref().is_ok_and(|h| unanchored_read(owner, h.as_ref(), principal));
                if let Some(attrs) = gate.filter(|_| gate_unanchored.is_none()) {
                    let owner = attrs.str_of("$owner").unwrap_or("anonymous");
                    gate_unanchored = Some((readable(owner), handed.is_err()));
                }
                for slot in &mut slots {
                    slot.close(readable);
                }
                // With folder rules off no anchor can follow, so this is the verdict.
                if !self.policy_inheritance {
                    if let Some((allowed, malformed)) = gate_unanchored.filter(|_| gate.is_some()) {
                        if let Some(denied) = shared_verdict(gate.take(), allowed, malformed, &mut [], &mut totals) {
                            return Ok(denied);
                        }
                    }
                    for slot in &mut slots {
                        slot.settle_unanchored(readable);
                    }
                    let total = settled_total(&slots, bound);
                    totals = Totals { admitted: total, refused: total };
                }
            }

            // The record as a holder. A deleted bound object holds nothing; a buffered ancestor holds its buffer.
            if held.deleted_bound == Some(ancestor.as_str()) {
                continue;
            }
            let buffered = held.foreign.get(&ancestor);
            let attrs = match (buffered, found.record.as_deref()) {
                (Some(b), _) => &b.attrs,
                (None, Some(record)) => record,
                (None, None) => continue,
            };
            let creator = buffered.is_some_and(|b| b.pending_create).then(|| principal.label());
            let mut own: Option<Option<bool>> = None;
            for (rule, slot) in wanted.iter().zip(&mut slots) {
                // ADR-0087 D4: a slot's pre-mount `value` is never inherited.
                if !slot.wants_holder()
                    || crate::secrets::is_mount_value_member(
                        self.secrets_mount_pattern.as_deref(),
                        &ancestor,
                        rule.name(),
                    )
                {
                    continue;
                }
                let Some(value) = attrs.get(rule.name()) else { continue };
                if own == Some(Some(false)) || !self.holder_admits(&ancestor, attrs, creator, rule, principal) {
                    slot.hide(&ancestor);
                    continue;
                }
                // Condition 1, once per record.
                let verdict = *own.get_or_insert_with(|| {
                    let parsed = found.policy.clone().filter(|_| buffered.is_none());
                    holder_verdict(attrs, parsed, principal, self.owner_needs_no_walk(attrs, principal))
                });
                let size = size_of(value);
                let (fits, place) = match verdict {
                    Some(false) => {
                        slot.hide(&ancestor);
                        continue;
                    }
                    Some(true) if slot.undecided.is_some() => {
                        if !slot.unanchored_filled() {
                            let stand = Stand { who: Who::Fallback, owner: String::new(), readable: Some(true) };
                            slot.unanchored.push(stand);
                        }
                        (totals.refused.add(size, bound), &mut slot.fallback)
                    }
                    Some(true) => {
                        let (a, r) = (totals.admitted.add(size, bound), totals.refused.add(size, bound));
                        (a || r, &mut slot.settled)
                    }
                    // The nearer undecided value waits for the same anchor; with none, this one may stand in.
                    None if slot.undecided.is_some() => {
                        let owner = acl_owner_of(attrs, creator);
                        let kind = owner_kind(&owner, principal);
                        let same = |s: &Stand| s.readable.is_none() && owner_kind(&s.owner, principal) == kind;
                        if !slot.unanchored_filled() && !slot.unanchored.iter().any(same) {
                            let value = (size <= bound).then(|| kept(rule.name(), value));
                            let found = Found { holder: ancestor.clone(), value, size };
                            slot.unanchored.push(Stand { who: Who::Farther(found), owner, readable: None });
                        }
                        continue;
                    }
                    None => {
                        let owner = acl_owner_of(attrs, creator);
                        slot.unanchored = vec![Stand { who: Who::Near, owner, readable: None }];
                        (totals.admitted.add(size, bound), &mut slot.undecided)
                    }
                };
                *place = Some(Found { holder: ancestor.clone(), value: fits.then(|| kept(rule.name(), value)), size });
            }
            // Both outcomes are past the bound, so no verdict can change the answer. While the object's own gate
            // is open the walk goes on: a refused caller is answered as for an absent object.
            let may_stand_in = |s: &Slot| s.unanchored.iter().any(|e| matches!(e.who, Who::Farther(_)));
            if gate.is_none() && totals.admitted.over && totals.refused.over && !slots.iter().any(may_stand_in) {
                return Err(PassError::TooLarge);
            }
        }
        // No anchor up to the root: what still waits for a `$policy` met none, so it is read as its owner's own.
        if gate.is_some() || slots.iter().any(|s| s.undecided.is_some()) {
            let readable = |owner: &str| unanchored_read(owner, None, principal);
            let verdict = gate.map(|attrs| {
                gate_unanchored.unwrap_or_else(|| (readable(attrs.str_of("$owner").unwrap_or("anonymous")), false))
            });
            for slot in &mut slots {
                slot.settle_unanchored(readable);
            }
            let (allowed, malformed) = verdict.unwrap_or_else(|| (slots.iter().any(|s| s.settled.is_some()), false));
            if let Some(denied) = shared_verdict(gate, allowed, malformed, &mut [], &mut totals) {
                return Ok(denied);
            }
            totals.admitted = settled_total(&slots, bound);
        }
        let mut total = totals.admitted;
        let (mut members, mut hidden) = (Vec::new(), Vec::new());
        for (rule, slot) in wanted.iter().zip(slots) {
            let name = rule.name().to_string();
            let near = slot.hidden.is_some();
            if let Some(holder) = slot.hidden {
                hidden.push(Withheld { name: name.clone(), place: Place::Ancestor(holder) });
            }
            if let Some(Found { holder, value, .. }) = slot.settled {
                // A value not kept has put the total past the bound.
                if let Some(value) = value {
                    members.push(Member { name, value, holder: Some(holder) });
                }
            } else if let (Some((attrs, owner)), Some(default)) = (defaults, rule.default_value()) {
                if !rule.admits_read(principal, owner, attrs) {
                    if !near {
                        hidden.push(Withheld { name, place: Place::Default });
                    }
                } else if total.add(size_of(default), bound) {
                    let value = kept(&name, default);
                    members.push(Member { name, value, holder: None });
                }
            }
        }
        if total.over {
            return Err(PassError::TooLarge);
        }
        Ok(Pass::Admitted { members, hidden })
    }

    /// Conditions 2 and 3 of ADR-0112 A1: the rule in effect at the object admits `principal` on the
    /// holder, and so does a direct read of the holder's member.
    fn holder_admits(
        &self,
        holder: &str,
        attrs: &crate::store::Attrs,
        creator: Option<&str>,
        rule: &PropertyRule,
        principal: &Principal,
    ) -> bool {
        let owner = acl_owner_of(attrs, creator);
        // `prop:x` resolves only against members of the holder that `principal` can read there, so a rule
        // in effect at the child is no oracle on hidden members.
        let mut ctx: crate::store::Attrs = BTreeMap::new();
        for x in rule.read_prop_names() {
            if let Some(xv) = attrs.get(x) {
                if self.member_read_permitted(holder, attrs, &owner, x, principal) {
                    ctx.insert(x.to_string(), xv.clone());
                }
            }
        }
        rule.admits_read(principal, &owner, &ctx)
            && self.member_read_permitted(holder, attrs, &owner, rule.name(), principal)
    }

    /// Whether any ancestor supplies `rule`'s property to `principal`.
    pub(super) fn has_holder(
        &self,
        path: &str,
        rule: &PropertyRule,
        principal: &Principal,
    ) -> std::result::Result<bool, InvokeError> {
        let ask = Ask {
            path,
            principal,
            held: Held::NOTHING,
            keep: Keep::Unbounded,
            project: Projection::Names,
            gate: None,
            defaults: None,
        };
        Ok(matches!(self.inherit_pass(ask, &[rule])?, Pass::Admitted { members, .. } if !members.is_empty()))
    }

    /// The holder values of `wanted` with no object gate and no default, by name.
    pub(super) fn held_values(
        &self,
        path: &str,
        wanted: &[&PropertyRule],
        principal: &Principal,
        held: Held<'_>,
        keep: Keep,
    ) -> std::result::Result<ByName, PassError> {
        let ask = Ask { path, principal, held, keep, project: Projection::All, gate: None, defaults: None };
        Ok(match self.inherit_pass(ask, wanted)? {
            Pass::Admitted { members, .. } => {
                members.into_iter().filter_map(|m| m.holder.map(|h| (m.name, (h, m.value)))).collect()
            }
            Pass::Denied { .. } => BTreeMap::new(),
        })
    }

    /// What a bound verb's snapshot holds: the holder values of `wanted`, or `None` when together they are
    /// past the bound. A verb is not refused for them (ADR-0112).
    pub(in crate::wasm_exec) fn seed_values(
        &self,
        path: &str,
        wanted: &[&PropertyRule],
        principal: &Principal,
    ) -> std::result::Result<Option<ByName>, InvokeError> {
        match self.held_values(path, wanted, principal, Held::NOTHING, Keep::Bounded) {
            Ok(values) => Ok(Some(values)),
            Err(PassError::TooLarge) => Ok(None),
            Err(PassError::Failed(e)) => Err(e),
        }
    }
}

impl ObjData {
    /// Keeps `found` for later gets while the frame's kept values stay within one read's bound, else hands it
    /// back.
    pub(in crate::wasm_exec) fn keep_inherited(
        &mut self,
        name: String,
        found: (String, Value),
    ) -> std::result::Result<(), (String, Value)> {
        let bytes = self.inherited_bytes.saturating_add(crate::strict_json::parsed_size(&found.1));
        if bytes > value_bound() {
            return Err(found);
        }
        self.inherited_bytes = bytes;
        self.inherited.insert(name, found);
        Ok(())
    }

    /// Drops everything resolved for inherited members.
    pub(in crate::wasm_exec) fn forget_inherited(&mut self) {
        self.inherited.clear();
        self.inherit_checked.clear();
        self.inherited_bytes = 0;
    }
}
