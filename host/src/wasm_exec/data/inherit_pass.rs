//! The one walk over an object's ancestors that resolves what a read inherits (ADR-0031, ADR-0112 A1) under the
//! policy inherited from them (ADR-0062): nearest first, each ancestor read and parsed once, one whole record held.
//!
//! A holder with no `$policy` of its own is judged by what is above it, which the walk reaches later: the nearest
//! marked anchor, or with none what the nearest ancestor that stores a `$policy` hands down (ADR-0226), like the
//! object read. The pass counts each way that can still turn out apart and keeps a value only while some way
//! that returns it fits, so a value the reader is not shown never causes a refusal. With folder rules off, the
//! signed-in owner of the object or of a holder needs no walk for it.

use super::*;
use serde_json::Value;
use std::rc::Rc;

/// Most parsed bytes of inherited values and used defaults one read returns.
const MAX_INHERITED_PARSED_BYTES: usize = 32 << 20;

const TOO_LARGE_DETAIL: &str = "the values this object inherits are too large to return together";

pub(super) fn value_bound() -> usize {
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
    /// As `Bounded`, with this much of the bound left.
    Within(usize),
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
    /// The `returned` members, and `filter`'s and `order`'s until the row has its place.
    Only {
        returned: &'a std::collections::BTreeSet<String>,
        filter: Option<&'a str>,
        order: Option<&'a str>,
    },
}

impl Projection<'_> {
    /// What a page load builds for an answer of this shape: `names` is filled with the members it uses, and of
    /// the others the load says whether their values name `subject`.
    pub(super) fn want<'w>(
        &self,
        names: &'w mut std::collections::BTreeSet<String>,
        subject: Option<&'w str>,
    ) -> crate::store::Want<'w> {
        match self {
            Self::All => return crate::store::Want::All,
            Self::Names => names.clear(),
            Self::Only { returned, filter, order } => {
                let placing = filter.iter().chain(order).map(|key| (*key).to_string());
                *names = returned.iter().cloned().chain(placing).collect();
            }
        }
        crate::store::Want::Only { names, subject }
    }

    /// Whether an admitted member of this name is in the answer.
    pub(super) fn lists(&self, name: &str) -> bool {
        match self {
            Self::All | Self::Names => true,
            Self::Only { returned, filter, order } => {
                returned.contains(name) || *filter == Some(name) || *order == Some(name)
            }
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

    /// Drops the members kept for the filter and the order alone.
    pub(super) fn after_filter(&self, members: &mut crate::store::Attrs) {
        if let Self::Only { returned, filter, order } = self {
            for key in filter.iter().chain(order) {
                if !returned.contains(*key) {
                    members.remove(*key);
                }
            }
        }
    }
}

/// Inherited values by name, each with the path of its holder.
pub(super) type ByName = BTreeMap<String, (String, Value)>;

/// One read's question to the pass.
#[derive(Clone, Copy)]
pub(super) struct Ask<'a> {
    pub(super) path: &'a str,
    pub(super) principal: &'a Principal,
    pub(super) held: Held<'a>,
    pub(super) keep: Keep,
    pub(super) project: Projection<'a>,
    /// The object's attributes, when the read is also gated by its `$policy.read`.
    pub(super) gate: Option<&'a crate::store::Attrs>,
    /// The object's attributes, or what of them names the caller, and the owner its rules see, when a property
    /// no holder supplies takes its default.
    pub(super) defaults: Option<(&'a crate::store::Attrs, &'a str)>,
    /// The walk ends in `timeout` before an ancestor read that would start after this.
    pub(super) until: Option<std::time::Instant>,
}

pub(super) enum Pass {
    /// The object's gate refused; `unresolvable` when no governing policy could be established, `listed` when a
    /// list names the reader all the same (ADR-0228).
    Denied { unresolvable: bool, listed: bool },
    /// In the order the properties were asked for; one nothing supplies is absent. `hidden` names each property
    /// whose nearest value `principal` may not read, or with no holder whose default they may not. `listed` is what
    /// the list that decides about the gated object says; `None` where listing follows reading.
    Admitted { members: Vec<Member>, hidden: Vec<Withheld>, listed: Option<bool> },
}

pub(super) struct Member {
    pub(super) name: String,
    pub(super) value: Value,
    /// The ancestor that supplied it; `None` for a default.
    pub(super) holder: Option<String>,
}

/// The ways a read can still turn out for what the walk has met with nothing decided above it: a marked anchor
/// admits or refuses, or none does and the folder that hands reading down lists the reader or not, there is no
/// such folder, or it cannot be read.
const ANCHOR_ADMITS: usize = 0;
const ANCHOR_REFUSES: usize = 1;
const LISTED: usize = 2;
const UNLISTED: usize = 3;
const NOTHING_HANDED: usize = 4;
const UNREADABLE: usize = 5;
const VERDICTS: usize = 6;
/// A set of those ways has one bit for each.
const EVERY: u8 = (1 << VERDICTS) - 1;
const UNANCHORED: u8 = EVERY & !(1 << ANCHOR_ADMITS | 1 << ANCHOR_REFUSES);

/// A holder that supplies its slot's value under some verdicts.
struct Holder {
    path: String,
    /// The verdicts under which the reader may read it.
    admits: u8,
    /// `None` once no total that counts it still fits.
    value: Option<Value>,
}

#[derive(Default)]
struct Slot {
    /// Nearest first; each is admitted under a verdict no nearer one is.
    holders: Vec<Holder>,
    /// The nearest holder refused to the reader, unless a nearer one supplies the value.
    hidden: Option<String>,
}

impl Slot {
    /// The verdicts under which some holder supplies the value.
    fn covered(&self) -> u8 {
        self.holders.iter().fold(0, |covered, h| covered | h.admits)
    }

    /// Whether which holder supplies the value still depends on the verdict.
    fn pending(&self, possible: u8) -> bool {
        self.holders.first().is_some_and(|h| h.admits != possible)
    }

    /// Whether a holder still waits for the `$policy` above it.
    fn awaits_policy(&self) -> bool {
        self.holders.iter().any(|h| !matches!(h.admits & UNANCHORED, 0 | UNANCHORED))
    }

    /// Notes a refused holder. One beyond a holder that waits does not matter: that one is nearer, whichever way
    /// its verdict goes.
    fn hide(&mut self, holder: &str) {
        if self.holders.is_empty() && self.hidden.is_none() {
            self.hidden = Some(holder.to_string());
        }
    }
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

/// For each way the read can turn out, the total of the values it would then return.
#[derive(Default)]
struct Totals([Total; VERDICTS]);

impl Totals {
    /// Counts `size` under each of `verdicts`, and says whether any of those totals still holds it.
    fn add(&mut self, verdicts: u8, size: usize, bound: usize) -> bool {
        let mut fits = false;
        for (i, total) in self.0.iter_mut().enumerate() {
            if verdicts & (1 << i) != 0 {
                fits |= total.add(size, bound);
            }
        }
        fits
    }

    /// The verdicts whose total is within the bound.
    fn fitting(&self) -> u8 {
        self.0.iter().enumerate().filter(|(_, t)| !t.over).fold(0, |set, (i, _)| set | 1 << i)
    }
}

/// Applies what the walk learned: every verdict `i` now turns out as `source(i)` did.
fn narrow(slots: &mut [Slot], totals: &mut Totals, possible: u8, source: impl Fn(usize) -> usize) {
    let before = totals.0;
    for (i, total) in totals.0.iter_mut().enumerate() {
        *total = before[source(i)];
    }
    for Slot { holders, hidden } in slots {
        let mut covered = 0;
        holders.retain_mut(|h| {
            let admits = (0..VERDICTS).filter(|&i| h.admits & (1 << source(i)) != 0).fold(0u8, |set, i| set | 1 << i);
            h.admits = admits & possible;
            if h.admits == 0 && covered == 0 && hidden.is_none() {
                *hidden = Some(h.path.clone());
            }
            let wins = h.admits & !covered != 0;
            covered |= h.admits;
            wins
        });
    }
}

/// Drops each value that no verdict still within the bound would return.
fn prune(slots: &mut [Slot], fitting: u8) {
    for slot in slots {
        let mut covered = 0;
        for h in &mut slot.holders {
            if h.admits & !covered & fitting == 0 {
                h.value = None;
            }
            covered |= h.admits;
        }
    }
}

/// One ancestor record as a holder, with what is worked out of it once for every rule asked.
struct Holding<'a> {
    attrs: &'a crate::store::Attrs,
    creator: Option<&'a str>,
    owner: String,
    /// What names the caller here.
    named: std::cell::OnceCell<Rc<crate::store::Attrs>>,
    /// The verdict of the record's own read rule.
    own: Option<Option<bool>>,
}

impl<'a> Holding<'a> {
    fn new(attrs: &'a crate::store::Attrs, creator: Option<&'a str>) -> Self {
        let owner = acl_owner_of(attrs, creator);
        Self { attrs, creator, owner, named: Default::default(), own: None }
    }
}

/// The verdicts under which `principal` reads a holder with no `$policy`, owned by `owner`.
fn unjudged(owner: &str, principal: &Principal) -> u8 {
    let mut admits = 1 << ANCHOR_ADMITS | 1 << LISTED;
    if principal.subject.as_deref() == Some(owner) {
        admits |= 1 << UNLISTED;
    }
    if unanchored_read(owner, None, principal) {
        admits |= 1 << NOTHING_HANDED;
    }
    admits
}

/// The read verdict of a holder's own policy over its record, of which `named` is what names the caller.
fn judge(rule: &ParsedRule, record: &crate::store::Attrs, named: &crate::store::Attrs, principal: &Principal) -> bool {
    rule.policy.allows_read_ctx(principal, record.str_of("$owner").unwrap_or("anonymous"), Some(named))
}

/// What an anchor's own `list` says of `principal`, if it has one.
fn anchor_lists(rule: &ParsedRule, record: &Rc<crate::store::Attrs>, principal: &Principal) -> Option<bool> {
    let owner = record.str_of("$owner").unwrap_or("anonymous");
    rule.list.as_deref().map(|list| super::held_list_admits(list, owner, record, principal))
}

fn parse_policy(record: &crate::store::Attrs) -> Option<Rc<ParsedRule>> {
    let raw = record.get("$policy")?.as_str()?;
    crate::store::parse_object_policy(raw).map(|r| Rc::new(ParsedRule::of(&r)))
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

/// A verdict on the gated object while the walk goes on: whether it is read, whether that cannot be told, and what
/// the list that decides says of the reader.
#[derive(Clone, Copy)]
struct Verdict {
    allowed: bool,
    malformed: bool,
    listed: Option<bool>,
}

/// Applies an anchor's verdict, or the object's own where no anchor decides: the refusal when it closes it.
fn object_verdict(gate: Option<&crate::store::Attrs>, verdict: Verdict) -> Option<Pass> {
    let Verdict { allowed, malformed, listed } = verdict;
    // ADR-0136 D6: an object whose own `$owner` is not a string has no resolvable policy.
    let unresolvable = malformed || gate.is_some_and(|a| a.get("$owner").is_some_and(|v| !v.is_string()));
    let closed = gate.is_some() && (unresolvable || !allowed);
    verdict_span(allowed && !closed);
    closed.then_some(Pass::Denied { unresolvable, listed: !unresolvable && listed == Some(true) })
}

impl ExecCtx {
    /// Resolves `wanted`, inheritable properties the object does not store, for one read: each takes the nearest
    /// ancestor value `principal` could read on that ancestor (ADR-0112 A1), else its default when asked for.
    ///
    /// A store fault is `Unavailable`: the walk never continues past it to a farther holder, whose value would
    /// be the wrong answer. Past the bound it is [`PassError::TooLarge`], which as a read's error is
    /// `memory-limit`; only what it returns counts.
    pub(super) fn inherit_pass(&self, ask: Ask<'_>, wanted: &[&PropertyRule]) -> std::result::Result<Pass, PassError> {
        // An attempt ends early when a held buffer is first found to differ, which each is at most once. Only a
        // verb's own reads of an object (`get`, `get-at`, `get-many-at`) see held buffers, and no ancestor memo is
        // open there.
        loop {
            if let Some(pass) = self.inherit_once(ask, wanted)? {
                return Ok(pass);
            }
        }
    }

    /// One attempt of [`inherit_pass`](Self::inherit_pass); `None`: what it read is to be read again.
    fn inherit_once(&self, ask: Ask<'_>, wanted: &[&PropertyRule]) -> std::result::Result<Option<Pass>, PassError> {
        let Ask { path, principal, held, keep, project, mut gate, defaults, until } = ask;
        let mut listed: Option<bool> = None;
        // An object's own `$policy`, or its owner where nothing above can matter, decides it without a walk.
        if let Some(attrs) = gate.filter(|a| a.contains_key("$policy") || self.owner_needs_no_walk(a, principal)) {
            let (allowed, effective) = self.object_read_gate(path, attrs, principal)?;
            listed = effective.lists(principal);
            if !allowed {
                let unresolvable = matches!(effective.source, PolicySource::Unresolvable);
                return Ok(Some(Pass::Denied { unresolvable, listed: listed == Some(true) }));
            }
            gate = None;
        }
        let bound = match keep {
            Keep::Bounded => value_bound(),
            Keep::Within(left) => left,
            Keep::Unbounded => usize::MAX,
        };
        let size_of = |v: &Value| if keep == Keep::Unbounded { 0 } else { crate::strict_json::parsed_size(v) };
        // A member the answer does not list keeps its name and holder, never its value.
        let kept = |name: &str, v: &Value| if project.lists(name) { project.keep_value(v) } else { Value::Null };
        let possible = if self.policy_inheritance { EVERY } else { UNANCHORED };
        let mut slots: Vec<Slot> = wanted.iter().map(|_| Slot::default()).collect();
        let mut totals = Totals::default();
        // The object's verdict if no anchor is found; `None` until the walk meets the `$policy` above it.
        let mut gate_unanchored: Option<Verdict> = None;
        let mut floor = ancestor_memo_floor(path);
        // The rules above, once no value is looked for: a record that may hold one is read whole, and drops them.
        let mut ahead = Ahead::default();
        // A page counts the ancestors its rows ask for, so none is asked for that a row may not need.
        let alone = ancestor_memo_open();
        for (passed, ancestor) in ancestor_paths(path).into_iter().enumerate() {
            let waiting = gate.is_some() || slots.iter().any(|s| s.pending(possible));
            if !waiting && slots.iter().all(|s| s.covered() == possible) {
                break;
            }
            if until.is_some_and(|at| std::time::Instant::now() >= at) {
                return Err(PassError::Failed(InvokeError::Timeout));
            }
            // The stored record is read even where the frame holds a buffer or a deletion: it still governs
            // (ADR-0208 D6), and a fault on it fails the read.
            let open = wanted.iter().zip(&slots).filter(|(_, s)| s.covered() != possible);
            let mut names: Vec<&str> = open.map(|(r, _)| r.name()).collect();
            if (gate.is_some() && gate_unanchored.is_none()) || slots.iter().any(Slot::awaits_policy) {
                names.push("$policy");
            }
            #[cfg(test)]
            inherit_test_hooks::reached(inherit_test_hooks::Point::AskAncestor, &ancestor, "");
            // The nearest one often decides, so it is asked for on its own.
            let rest = || if alone || passed == 0 { Vec::new() } else { ancestor_paths(&ancestor) };
            let found =
                self.ancestor_of(&ancestor, &mut floor, Need::Holder(&names), &mut ahead, &rest).map_err(|e| {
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
                        // Its list may be judged by newer records.
                        ahead.clear();
                        let policy = found.policy.clone().or_else(|| parse_policy(anchor));
                        let owner = anchor.str_of("$owner").unwrap_or("anonymous");
                        let gated = gate.is_some();
                        Some(match policy {
                            None => Verdict { allowed: false, malformed: false, listed: None },
                            Some(p) => match self.taken_in_or_malformed(path, &ancestor, &p.policy.read, principal)? {
                                Some(more) => Verdict {
                                    allowed: more || super::anchor_admits_read(&p.policy, owner, anchor, principal),
                                    malformed: false,
                                    listed: gated.then(|| anchor_lists(&p, anchor, principal)).flatten(),
                                },
                                None => Verdict { allowed: false, malformed: true, listed: None },
                            },
                        })
                    }
                    Governance::Malformed(why) => {
                        emit_fault_record(format!(
                            "policy anchor walk failed closed for '{}': {why}",
                            crate::egress::escape_field(path)
                        ));
                        Some(Verdict { allowed: false, malformed: true, listed: None })
                    }
                };
                if let Some(verdict) = verdict {
                    if gate.is_some() {
                        listed = verdict.listed;
                    }
                    if let Some(denied) = object_verdict(gate.take(), verdict) {
                        return Ok(Some(denied));
                    }
                    let way = if verdict.allowed { ANCHOR_ADMITS } else { ANCHOR_REFUSES };
                    narrow(&mut slots, &mut totals, possible, |_| way);
                }
            }

            // The record as the nearest `$policy` above what still waits for one.
            if ((gate.is_some() && gate_unanchored.is_none()) || slots.iter().any(Slot::awaits_policy))
                && found.record.as_deref().is_some_and(|r| r.contains_key("$policy"))
            {
                let mut handed = hand_down(ancestor.clone(), found.clone());
                if let Err(why) = &handed {
                    emit_fault_record(format!(
                        "policy anchor walk failed closed for '{}': {why}",
                        crate::egress::escape_field(path)
                    ));
                }
                // Whether the lists the folder's own `inherited` stands for have the reader, for each list it hands
                // down.
                let (mut more_read, mut more_list) = (false, false);
                if let Ok(Some(h)) = &handed {
                    if h.takes_in().is_some() {
                        // The lists above are read now, and what is left of the walk may not be older.
                        ahead.clear();
                    }
                    match self.taken_in_or_malformed(path, &h.path, h.takes_in().unwrap_or_default(), principal)? {
                        Some(found) => {
                            let holds = |list: &Option<Vec<Subject>>| {
                                found && list.as_ref().is_some_and(|l| l.contains(&Subject::Inherited))
                            };
                            (more_read, more_list) = (holds(&h.read), holds(&h.list));
                        }
                        None => handed = Err(AnchorWalkError::Malformed("a record above the folder is malformed")),
                    }
                }
                if let Some(attrs) = gate.filter(|_| gate_unanchored.is_none()) {
                    let owner = attrs.str_of("$owner").unwrap_or("anonymous");
                    let readable =
                        more_read || handed.as_ref().is_ok_and(|h| unanchored_read(owner, h.as_ref(), principal));
                    let folder = handed.as_ref().ok().and_then(Option::as_ref);
                    let listed = folder.and_then(|h| h.lists(owner, principal)).map(|named| named || more_list);
                    gate_unanchored = Some(Verdict { allowed: readable, malformed: handed.is_err(), listed });
                }
                let way = match &handed {
                    Ok(Some(h)) if h.read.is_some() => {
                        if more_read || h.reads(principal) {
                            LISTED
                        } else {
                            UNLISTED
                        }
                    }
                    Ok(_) => NOTHING_HANDED,
                    Err(_) => UNREADABLE,
                };
                narrow(&mut slots, &mut totals, possible, |i| if (1 << i) & UNANCHORED != 0 { way } else { i });
                // With folder rules off no anchor can follow, so this is the object's verdict.
                if let Some(verdict) = gate_unanchored.filter(|_| !self.policy_inheritance) {
                    if let Some(attrs) = gate.take() {
                        listed = verdict.listed;
                        if let Some(denied) = object_verdict(Some(attrs), verdict) {
                            return Ok(Some(denied));
                        }
                    }
                }
            }

            // The record as a holder. A deleted bound object holds nothing; a buffered ancestor holds its buffer.
            if held.deleted_bound == Some(ancestor.as_str()) {
                continue;
            }
            let buffered = held.foreign.get(&ancestor);
            if buffered.is_some_and(|b| b.deleted) || (buffered.is_none() && found.record.is_none()) {
                continue;
            }
            // The stored record with the frame's writes of it that it accepts, asked at most once (ADR-0080).
            let view = std::cell::OnceCell::new();
            let creator = buffered.is_some_and(|b| b.pending_create).then(|| principal.label());
            let mut copy = buffered.map(|b| Holding::new(&b.attrs, creator));
            let (mut stored, mut written) = (None, None);
            // For a buffered ancestor, asked once whatever the names: its own gate, and the stored row.
            let (mut holder_gate, looked) = (None, std::cell::Cell::new(false));
            if let Some(buf) = buffered {
                let differed = buf.found_different();
                let mut of_buffer = buf.copy(&ancestor);
                of_buffer.same = Some(&looked);
                let open = wanted.iter().zip(&slots).filter(|(_, s)| s.covered() != possible);
                of_buffer.compare_ahead(self, open.map(|(rule, _)| (rule.name(), Some(*rule))))?;
                if !differed && buf.found_different() {
                    return Ok(None);
                }
            }
            for (rule, slot) in wanted.iter().zip(&mut slots) {
                if slot.covered() == possible {
                    continue;
                }
                if buffered.is_some() && until.is_some_and(|at| std::time::Instant::now() >= at) {
                    return Err(PassError::Failed(InvokeError::Timeout));
                }
                let mut from_buffer = buffered.is_some();
                // Whether the stored record is judged with the frame's writes on it.
                let mut with_writes = false;
                // `None`: the record holds no value of the name.
                let judged = loop {
                    if !from_buffer && stored.is_none() {
                        stored = found.record.as_deref().map(|record| Holding::new(record, None));
                    }
                    let source = match (from_buffer, with_writes) {
                        (true, _) => copy.as_mut(),
                        (false, false) => stored.as_mut(),
                        (false, true) => written.as_mut(),
                    };
                    let holding = source.filter(|h| h.attrs.contains_key(rule.name()));
                    let judged = match holding {
                        None => None,
                        Some(Holding { attrs, creator, owner, named, own }) => {
                            let attrs: &crate::store::Attrs = attrs;
                            // What names the caller here, for every rule asked below.
                            let name_all = || {
                                let kept = found.record.as_ref().filter(|_| !from_buffer && !with_writes);
                                kept.and_then(|record| super::memoised_naming(record, principal))
                                    .unwrap_or_else(|| Rc::new(crate::policy::naming(principal, attrs.iter())))
                            };
                            #[cfg(test)]
                            inherit_test_hooks::reached(
                                inherit_test_hooks::Point::HolderVerdict,
                                &ancestor,
                                rule.name(),
                            );
                            if *own == Some(Some(false))
                                || !self.holder_admits(&ancestor, owner, named.get_or_init(name_all), rule, principal)
                            {
                                Some(0)
                            } else {
                                // Condition 1, once per record.
                                let verdict = match *own {
                                    Some(verdict) => verdict,
                                    None => {
                                        let parsed = found.policy.clone().filter(|_| !from_buffer);
                                        let judged = as_created(attrs, *creator);
                                        *own.insert(self.holder_verdict(
                                            path,
                                            &ancestor,
                                            &judged,
                                            named.get_or_init(name_all),
                                            parsed,
                                            principal,
                                        )?)
                                    }
                                };
                                Some(match verdict {
                                    Some(true) => possible,
                                    Some(false) => 0,
                                    None => unjudged(owner, principal) & possible,
                                })
                            }
                        }
                    };
                    // Judged first, then asked: where the buffer no longer answers, the stored record is judged.
                    if let Some(buf) = buffered.filter(|_| from_buffer) {
                        let differed = buf.found_different();
                        // Only a read the holder itself admits settles that nothing changed, whatever the rule says.
                        let admitted = buf.compared.get().is_none()
                            && match holder_gate {
                                Some(gate) => gate,
                                None => *holder_gate.insert(self.object_read_allowed_checked(
                                    &ancestor,
                                    &as_created(&buf.attrs, creator),
                                    principal,
                                )?),
                            };
                        let admitted = admitted.then_some(principal);
                        let mut of_buffer = buf.copy(&ancestor);
                        of_buffer.same = Some(&looked);
                        let answers = of_buffer.answers(self, rule.name(), Some(rule), false, admitted, None)?;
                        // What this pass read before a first difference was found is not answered from.
                        if !differed && buf.found_different() {
                            return Ok(None);
                        }
                        if !answers {
                            from_buffer = false;
                            let record = found.record.as_deref();
                            let asked = record.filter(|r| crate::wasm_exec::reads_by_written(&[*rule], r, &buf.wrote));
                            if let Some(record) = asked {
                                if view.get().is_none() {
                                    let writes = crate::wasm_exec::OwnWrites {
                                        path: &ancestor,
                                        wrote: &buf.wrote,
                                        values: &buf.attrs,
                                        shared: None,
                                    };
                                    let accepted =
                                        crate::wasm_exec::accepted_view(self, principal, &writes, false, record, true)?;
                                    let _ = view.set(accepted);
                                }
                                if let Some(accepted) = view.get().and_then(Option::as_ref) {
                                    written.get_or_insert_with(|| Holding::new(accepted, None));
                                    with_writes = true;
                                }
                            }
                            continue;
                        }
                    }
                    break judged;
                };
                let Some(admits) = judged else { continue };
                if admits == 0 {
                    slot.hide(&ancestor);
                    continue;
                }
                let wins = admits & !slot.covered();
                if wins == 0 {
                    continue;
                }
                // A name the frame wrote answers from the buffer, so the view holds the stored value of this one.
                let source = if from_buffer { &copy } else { &stored };
                let Some(value) = source.as_ref().and_then(|h| h.attrs.get(rule.name())) else { continue };
                let size = size_of(value);
                let value = totals.add(wins, size, bound).then(|| kept(rule.name(), value));
                slot.holders.push(Holder { path: ancestor.clone(), admits, value });
            }
            prune(&mut slots, totals.fitting());
            #[cfg(test)]
            inherit_test_hooks::note_kept(
                slots.iter().flat_map(|s| &s.holders).filter_map(|h| h.value.as_ref()).map(size_of).sum(),
            );
            // No verdict still fits, so none can change the answer. While the object's own gate is open the walk
            // goes on: a refused caller is answered as for an absent object.
            if gate.is_none() && totals.fitting() & possible == 0 {
                return Err(PassError::TooLarge);
            }
        }
        // No anchor up to the root: what still waits for a `$policy` met none, so it is read as its owner's own.
        if gate.is_some() || slots.iter().any(|s| s.pending(possible)) {
            let verdict = gate.map(|attrs| {
                gate_unanchored.unwrap_or_else(|| Verdict {
                    allowed: unanchored_read(attrs.str_of("$owner").unwrap_or("anonymous"), None, principal),
                    malformed: false,
                    listed: None,
                })
            });
            if let Some(verdict) = verdict {
                listed = verdict.listed;
            }
            narrow(&mut slots, &mut totals, possible, |_| NOTHING_HANDED);
            let verdict = verdict.unwrap_or_else(|| Verdict {
                allowed: slots.iter().any(|s| !s.holders.is_empty()),
                malformed: false,
                listed: None,
            });
            if let Some(denied) = object_verdict(gate, verdict) {
                return Ok(Some(denied));
            }
        }
        // With nothing left to tell, every total is the same.
        let mut total = totals.0[NOTHING_HANDED];
        let (mut members, mut hidden) = (Vec::new(), Vec::new());
        for (rule, slot) in wanted.iter().zip(slots) {
            let name = rule.name().to_string();
            let near = slot.hidden.is_some();
            if let Some(holder) = slot.hidden {
                hidden.push(Withheld { name: name.clone(), place: Place::Ancestor(holder) });
            }
            if let Some(Holder { path: holder, value, .. }) = slot.holders.into_iter().next() {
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
        Ok(Some(Pass::Admitted { members, hidden, listed }))
    }

    /// Condition 1 for the holder at `holder` its own record judges; `None` for one with no `$policy`, which what is
    /// above it judges, unless its owner is reading and needs no walk. `named` is what of `attrs` names `principal`,
    /// and `parsed` the record's `$policy` when the read already parsed it.
    fn holder_verdict(
        &self,
        path: &str,
        holder: &str,
        attrs: &crate::store::Attrs,
        named: &crate::store::Attrs,
        parsed: Option<Rc<ParsedRule>>,
        principal: &Principal,
    ) -> std::result::Result<Option<bool>, InvokeError> {
        let allowed = if attrs.get("$owner").is_some_and(|v| !v.is_string()) {
            false
        } else if attrs.contains_key("$policy") {
            match parsed.or_else(|| parse_policy(attrs)) {
                None => false,
                Some(p) => self
                    .taken_in_or_malformed(path, holder, &p.policy.read, principal)?
                    .is_some_and(|more| more || judge(&p, attrs, named, principal)),
            }
        } else if self.owner_needs_no_walk(attrs, principal) {
            true
        } else {
            return Ok(None);
        };
        verdict_span(allowed);
        Ok(Some(allowed))
    }

    /// [`taken_in`](ExecCtx::taken_in) for a list the read of `path` met at `holder`; `None` where a record above
    /// is malformed. A store fault fails the read.
    fn taken_in_or_malformed(
        &self,
        path: &str,
        holder: &str,
        list: &[Subject],
        principal: &Principal,
    ) -> std::result::Result<Option<bool>, InvokeError> {
        match self.taken_in(holder, list, principal) {
            Ok(more) => Ok(Some(more)),
            Err(AnchorWalkError::Malformed(why)) => {
                emit_fault_record(format!(
                    "policy anchor walk failed closed for '{}': {why}",
                    crate::egress::escape_field(path)
                ));
                Ok(None)
            }
            Err(e) => {
                verdict_span(false);
                Err(self.anchor_walk_refusal(path, &e))
            }
        }
    }

    /// Conditions 2 and 3 of ADR-0112 A1: the rule in effect at the object admits `principal` on the
    /// holder, and so does a direct read of the holder's member. `named` is what names `principal` there.
    fn holder_admits(
        &self,
        holder: &str,
        owner: &str,
        named: &crate::store::Attrs,
        rule: &PropertyRule,
        principal: &Principal,
    ) -> bool {
        // `prop:x` resolves only against members of the holder that `principal` can read there, so a rule
        // in effect at the child is no oracle on hidden members.
        let mut ctx: crate::store::Attrs = BTreeMap::new();
        for x in rule.read_prop_names() {
            if let Some(xv) = named.get(x) {
                if self.member_read_permitted(holder, named, owner, x, principal) {
                    ctx.insert(x.to_string(), xv.clone());
                }
            }
        }
        rule.admits_read(principal, owner, &ctx)
            && self.member_read_permitted(holder, named, owner, rule.name(), principal)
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
            until: None,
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
        let ask =
            Ask { path, principal, held, keep, project: Projection::All, gate: None, defaults: None, until: None };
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
