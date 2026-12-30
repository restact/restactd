//! Deleting an object that decides about the objects below it.
//!
//! A governing anchor (`"inherit": true`, ADR-0199) supplies the whole effective policy of every
//! descendant that stores none and has no nearer anchor. Deleting it would move those descendants
//! out of its owner's control, which is what a `$policy` write does and only the policy's owner
//! may do. So the delete needs that authority too (`ExecCtx::may_set_policy`), and is refused,
//! removing nothing, while the anchor governs any stored object.
//!
//! A delete also gives no object new readers or finders (ADR-0226 D5, ADR-0228): one that stores a
//! `$policy`, handing reading or listing down or shielding what is below it from a folder that does,
//! is refused while a stored object below would be read or listed by someone new once it is gone.

use super::data::{FolderAbove, Hands};
use super::*;
use crate::policy::Subject;
use crate::store::Query;
use crate::telemetry::facade::TARGET_ANCESTRY;
use std::collections::BTreeSet;

/// The `restact_code` of the refusal.
pub(crate) const ANCHOR_CODE: &str = "governing-anchor";

/// How many descendants one check visits before it fails closed: the ancestor-creation probe's bound,
/// which equals the object query scan's.
pub(crate) const GOVERNED_DESCENDANT_BOUND: usize = crate::store::FOREIGN_DESCENDANT_BOUND;

/// Paths per listing of the walk.
const PAGE: usize = 500;

/// Parsed bytes after which one load of the walk ends, so a page of large records is never held whole.
const LOAD_BYTES: usize = 4 << 20;

/// What a delete must find none of below the object it removes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeleteGuard {
    /// An object the marked anchor governs (ADR-0199).
    Anchor,
    /// An object that a folder farther up would hand its `read` or `list` to (ADR-0226 D5, ADR-0228); `reads` where that
    /// includes reading, which `inherited` takes in.
    FartherFolder { reads: bool },
    /// An object that everyone would read or list, because `anonymous` owns it or nobody does (ADR-0226 D5).
    Everyone,
}

/// What the walk below the object found.
enum Governed {
    /// No stored descendant that the delete must not leave behind.
    None,
    /// The first one in path order that does.
    Descendant(String),
    /// The bound was reached with none governed.
    Bound,
}

/// Whether stored attributes are those of a governing anchor: a parseable `$policy` marked
/// `inherit`. An unparseable one is no anchor for this rule; it governs nothing (the object plane
/// resolves it to deny-all, restact#205).
pub(crate) fn stores_governing_anchor(attrs: &crate::store::Attrs) -> bool {
    attrs.str_of("$policy").is_some_and(crate::store::object_policy_marked_inherit)
}

/// Whether `anonymous` owns the object, or nobody does.
pub(super) fn open_to_all(attrs: &crate::store::Attrs) -> bool {
    attrs.get("$owner").is_none_or(|o| o.as_str() == Some("anonymous"))
}

/// What a folder decides for the objects right below it, and for which decision it already admits everyone: such a
/// decision can admit nobody new once the folder is gone.
pub(super) struct Handing {
    hands: Hands,
    all_read: bool,
    /// Listing follows reading where the folder hands no listing down.
    all_list: bool,
}

impl Handing {
    /// Of the folder with these stored attributes. A `$policy` that cannot be read may have handed anything down.
    pub(super) fn of(attrs: &crate::store::Attrs) -> Self {
        let Some(record) = attrs.str_of("$policy").and_then(crate::store::parse_object_policy) else {
            return Self { hands: Hands { read: true, list: true }, all_read: false, all_list: false };
        };
        let hands = Hands { read: record.inherit.hands_read(), list: record.inherit.hands_list() };
        let read = record.to_policy().read;
        let all_read = hands.read && read.contains(&Subject::Public);
        let all_list = match hands.list {
            true => record.list_subjects().unwrap_or(read).contains(&Subject::Public),
            false => all_read,
        };
        Self { hands, all_read, all_list }
    }

    /// Whether nobody new can come to read or list what is below.
    pub(super) fn admits_all(&self) -> bool {
        self.all_read && self.all_list
    }

    /// Whether a folder farther up that hands `above` down can admit someone new.
    pub(super) fn passes_to(&self, above: Hands) -> bool {
        (above.read && !self.all_read) || ((above.read || above.list) && !self.all_list)
    }

    /// Whether an object open to all by default can gain a reader or a finder where nothing above decides.
    pub(super) fn opens(&self) -> bool {
        (self.hands.read && !self.all_read) || ((self.hands.read || self.hands.list) && !self.all_list)
    }
}

/// Whether an object between the deleted one and a descendant keeps the descendant out of the rule: any marked
/// anchor for the anchor rule, else any object with a `$policy`, which is then the nearest one above it.
fn stands_between(guard: DeleteGuard, attrs: &crate::store::Attrs) -> bool {
    match guard {
        DeleteGuard::Anchor => stores_governing_anchor(attrs),
        DeleteGuard::FartherFolder { .. } | DeleteGuard::Everyone => attrs.contains_key("$policy"),
    }
}

/// The one detail text of every refusal; `x` is escaped for a single line. It names no descendant.
pub(crate) fn anchor_detail(x: &str) -> String {
    let x = crate::egress::escape_for_audit(x);
    format!(
        "cannot delete '{x}': its '$policy' might decide who reaches objects below it, and deleting it could \
         change that. This is not retryable: resubmitting the request unchanged will not succeed. Delete those \
         objects or give each a '$policy' of its own first; if this object's '$policy' has '\"inherit\": true', \
         removing that marker also lifts the governing-anchor rule."
    )
}

#[cfg(test)]
impl WasmtimeExecutor {
    /// The anchor rule's refusal with the bound given, for the test of the bound.
    pub(crate) fn anchor_delete_refusal_within(
        &self,
        anchor: &str,
        principal: &Principal,
        bound: usize,
    ) -> std::result::Result<(), InvokeError> {
        self.ctx.refuse_delete_over_stored_within(DeleteGuard::Anchor, anchor, principal, bound, &Default::default())
    }
}

impl ExecCtx {
    /// Whether deleting the object with these stored attributes falls under the anchor rule: policy
    /// inheritance is on and the object is a governing anchor.
    pub(crate) fn deletes_governing_anchor(&self, attrs: &crate::store::Attrs) -> bool {
        self.policy_inheritance && stores_governing_anchor(attrs)
    }

    /// Whether `principal` has the authority a delete of this object needs beyond its `delete` list: always,
    /// unless it is a governing anchor, which also needs the authority to write its `$policy` (ADR-0199).
    /// The one decision `DELETE` enforces and `?meta=access` reports.
    pub(crate) fn anchor_delete_authority(
        &self,
        object_path: &str,
        attrs: &crate::store::Attrs,
        principal: &Principal,
    ) -> std::result::Result<bool, InvokeError> {
        if !self.deletes_governing_anchor(attrs) {
            return Ok(true);
        }
        self.may_set_policy(object_path, attrs, principal)
    }

    /// What a delete of the object with these stored attributes must find none of below it, if anything can be
    /// there. What is above it is decided here, once, so a delete that can admit nobody new walks nothing below.
    /// `departing` is as for [`Self::refuse_delete_over_stored`].
    pub(crate) fn delete_guard(
        &self,
        object_path: &str,
        attrs: &crate::store::Attrs,
        departing: &BTreeSet<String>,
    ) -> std::result::Result<Option<DeleteGuard>, InvokeError> {
        if self.deletes_governing_anchor(attrs) {
            return Ok(Some(DeleteGuard::Anchor));
        }
        if !attrs.contains_key("$policy") {
            return Ok(None);
        }
        let handing = Handing::of(attrs);
        if handing.admits_all() {
            return Ok(None);
        }
        let refused = |e| self.anchor_walk_refusal(object_path, &e);
        Ok(match self.folder_above(object_path, Some(departing)).map_err(refused)? {
            FolderAbove::Anchor => None,
            FolderAbove::Folder { hands: Ok(above), .. } if handing.passes_to(above) => {
                Some(DeleteGuard::FartherFolder { reads: above.read })
            }
            FolderAbove::Folder { hands: Err(e), .. } => return Err(refused(e)),
            FolderAbove::Folder { .. } | FolderAbove::Nothing => handing.opens().then_some(DeleteGuard::Everyone),
        })
    }

    /// Refuse the delete of `object` while a stored object below it is one `guard` names, or the walk reaches its
    /// bound. The commit calls it under the object's write lock, after every other refusal a caller can cause and
    /// before anything is published or removed; a verb's call-time check calls it with no lock.
    ///
    /// `departing` holds the paths the same commit deletes with the object (an atomic invocation's write set, or
    /// the frame's earlier deletes judged at a call): they are gone when it goes, so they govern nothing.
    pub(crate) fn refuse_delete_over_stored(
        &self,
        guard: DeleteGuard,
        object: &str,
        principal: &Principal,
        departing: &BTreeSet<String>,
    ) -> std::result::Result<(), InvokeError> {
        self.refuse_delete_over_stored_within(guard, object, principal, GOVERNED_DESCENDANT_BOUND, departing)
    }

    fn refuse_delete_over_stored_within(
        &self,
        guard: DeleteGuard,
        anchor: &str,
        principal: &Principal,
        bound: usize,
        departing: &BTreeSet<String>,
    ) -> std::result::Result<(), InvokeError> {
        let found = self.first_governed_below(guard, anchor, bound, departing)?;
        let x = crate::egress::escape_field(anchor);
        let who = crate::egress::escape_field(principal.label());
        match found {
            Governed::None => return Ok(()),
            Governed::Descendant(p) => {
                let p = crate::egress::escape_field(&p);
                tracing::warn!(
                    target: TARGET_ANCESTRY,
                    "governing-anchor: refused delete of '{x}' by {who}: first governed object '{p}'"
                );
            }
            Governed::Bound => {
                tracing::warn!(
                    target: TARGET_ANCESTRY,
                    "governing-anchor: refused delete of '{x}' by {who}: check limit reached ({bound} objects visited, none governed)"
                );
            }
        }
        Err(InvokeError::Refused { code: ANCHOR_CODE.into(), detail: anchor_detail(anchor) })
    }

    /// [`Self::refuse_delete_over_stored`] for the objects an atomic frame has buffered but not stored, which will
    /// store no `$policy` and be owned by `principal`: the delete is refused as it is for a stored one (ADR-0199 D2).
    pub(crate) fn refuse_delete_over_creates(
        &self,
        guard: DeleteGuard,
        object: &str,
        principal: &Principal,
        created: &BTreeSet<String>,
        departing: &BTreeSet<String>,
    ) -> std::result::Result<(), InvokeError> {
        if guard == DeleteGuard::Everyone && principal.label() != "anonymous" {
            return Ok(());
        }
        let anchor = object.trim_matches('/');
        for c in created {
            let c = c.trim_matches('/');
            if departing.contains(c) || !c.strip_prefix(anchor).is_some_and(|r| r.starts_with('/')) {
                continue;
            }
            let mut nearer = false;
            for a in super::data::ancestor_paths(c).iter().take_while(|a| a.len() > anchor.len()) {
                if departing.contains(a.as_str()) {
                    continue;
                }
                // An unreadable row is no proof the child is governed elsewhere: fail closed.
                let attrs = self.store.get_attrs(a).map_err(|e| super::data::store_fault(a, "read", &e))?;
                if stands_between(guard, &attrs) {
                    nearer = true;
                    break;
                }
            }
            if !nearer {
                let x = crate::egress::escape_field(anchor);
                let who = crate::egress::escape_field(principal.label());
                tracing::warn!(
                    target: TARGET_ANCESTRY,
                    "governing-anchor: refused delete of '{x}' by {who}: the invocation creates an object below it"
                );
                return Err(InvokeError::Refused { code: ANCHOR_CODE.into(), detail: anchor_detail(anchor) });
            }
        }
        Ok(())
    }

    /// Walk the stored objects strictly below `anchor` in path order for the first that takes its readers from above
    /// (no `$policy`, or for a rule about lists one whose `read` holds `inherited`), has no
    /// object between the two that [`stands_between`], and, for [`DeleteGuard::Everyone`], is open to all. A parent
    /// sorts before its children, so every nearer one of a row has been seen when the row is reached. A descendant
    /// whose `$policy` does not parse stores one and is not counted.
    fn first_governed_below(
        &self,
        guard: DeleteGuard,
        anchor: &str,
        bound: usize,
        departing: &BTreeSet<String>,
    ) -> std::result::Result<Governed, InvokeError> {
        let anchor = anchor.trim_matches('/');
        let deadline = lazy_deadline();
        let mut nearer: HashSet<String> = HashSet::new();
        let mut cursor = None;
        let mut visited = 0usize;
        // Paths one load asks for: about twice what the last one used when it stopped early, as a listing does.
        let mut ask = PAGE;
        // A live isolation worker may have stored objects this process's cached index lacks. At commit
        // the anchor's lock means each of those writes has finished; a call-time check holds no lock
        // and the commit repeats it (ADR-0209).
        self.store.note_foreign_write();
        let fault = |e: std::io::Error| {
            if e.kind() == std::io::ErrorKind::TimedOut {
                InvokeError::Timeout
            } else {
                super::data::store_fault(anchor, "read", &e)
            }
        };
        loop {
            if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                return Err(InvokeError::Timeout);
            }
            let q = Query {
                prefix: format!("{anchor}/"),
                order_by: None,
                descending: false,
                predicate: None,
                limit: PAGE,
                cursor,
                deadline,
            };
            let (keys, next) = self.store.page_keys(&q).map_err(fault)?;
            let paths: Vec<String> = keys.into_iter().map(|k| k.path).collect();
            let mut rest = paths.as_slice();
            while !rest.is_empty() {
                // Each load is judged and dropped before the next.
                let asked = &rest[..ask.min(rest.len())];
                let (rows, covered) =
                    self.store.load_rows(asked, crate::store::Want::All, LOAD_BYTES, deadline).map_err(fault)?;
                ask = if covered < asked.len() { covered.saturating_mul(2) } else { ask.saturating_mul(2).min(PAGE) };
                let (judged, after) = rest.split_at(covered);
                rest = after;
                let mut rows = rows.into_iter().peekable();
                for path in judged {
                    let row = rows.next_if(|r| r.path == *path);
                    if departing.contains(path.trim_matches('/')) {
                        continue;
                    }
                    if visited >= bound {
                        return Ok(Governed::Bound);
                    }
                    visited += 1;
                    // A listed path with no record is judged as one that stores no `$policy`: a filesystem batch
                    // takes a deleted record away before it commits, and may yet put it back.
                    if let Some(row) = &row {
                        if row.attrs.contains_key("$policy") {
                            if stands_between(guard, &row.attrs) {
                                nearer.insert(path.trim_matches('/').to_string());
                            }
                            // With no reading handed down from above, `inherited` admits nobody.
                            if matches!(guard, DeleteGuard::Everyone | DeleteGuard::FartherFolder { reads: false })
                                || !super::governor_hold::takes_from_above(row.attrs.get("$policy"))
                            {
                                continue;
                            }
                        } else if guard == DeleteGuard::Everyone && !open_to_all(&row.attrs) {
                            continue;
                        }
                    }
                    let under_nearer = !nearer.is_empty()
                        && super::data::ancestor_paths(path)
                            .iter()
                            .take_while(|a| a.len() > anchor.len())
                            .any(|a| nearer.contains(a));
                    if !under_nearer {
                        return Ok(Governed::Descendant(path.clone()));
                    }
                }
            }
            match next {
                Some(c) => cursor = Some(c),
                None => return Ok(Governed::None),
            }
        }
    }
}
