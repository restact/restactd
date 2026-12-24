//! Deleting a governing anchor (ADR-0199, restactd#2241).
//!
//! An object whose stored `$policy` carries `inherit: true` supplies the whole effective policy
//! of every descendant that stores none and has no nearer anchor. Deleting it would move those
//! descendants to the next anchor above or to the omitted-policy defaults (`read: [public]`), which
//! is what a `$policy` write does and only the policy's owner may do. So the delete needs that
//! authority too (`ExecCtx::may_set_policy`), and is refused, removing nothing, while the anchor
//! governs any stored object.

use super::*;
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

/// What the walk below an anchor found.
enum Governed {
    /// No stored descendant takes its policy from the anchor.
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

/// The one detail text of every refusal; `x` is escaped for a single line. It names no descendant.
pub(crate) fn anchor_detail(x: &str) -> String {
    let x = crate::egress::escape_for_audit(x);
    format!(
        "cannot delete '{x}': it is a governing anchor, and objects below it might take their policy from \
         it. This is not retryable: resubmitting the request unchanged will not succeed. Delete those \
         objects, give each a '$policy' of its own, or remove the 'inherit' marker from this object's \
         '$policy' first."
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
        self.ctx.refuse_delete_of_governing_anchor_within(anchor, principal, bound, &Default::default())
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

    /// Refuse the delete of governing anchor `anchor` while it governs a stored object, or the walk
    /// reaches its bound. The commit calls it under the anchor's write lock, after every other refusal
    /// a caller can cause and before anything is published or removed; a verb's call-time check calls
    /// it with no lock.
    ///
    /// `departing` holds the paths the same commit deletes with the anchor (an atomic invocation's write set, or
    /// the frame's earlier deletes judged at a call): they are gone when the anchor goes, so they govern nothing.
    pub(crate) fn refuse_delete_of_governing_anchor(
        &self,
        anchor: &str,
        principal: &Principal,
        departing: &BTreeSet<String>,
    ) -> std::result::Result<(), InvokeError> {
        self.refuse_delete_of_governing_anchor_within(anchor, principal, GOVERNED_DESCENDANT_BOUND, departing)
    }

    /// [`Self::refuse_delete_of_governing_anchor`] with the bound given, so a test can reach it.
    pub(crate) fn refuse_delete_of_governing_anchor_within(
        &self,
        anchor: &str,
        principal: &Principal,
        bound: usize,
        departing: &BTreeSet<String>,
    ) -> std::result::Result<(), InvokeError> {
        let found = self.first_governed_below(anchor, bound, departing)?;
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

    /// [`Self::refuse_delete_of_governing_anchor`] for the objects an atomic frame has buffered but not stored:
    /// a create under `anchor` with no surviving marked anchor between would take its policy from `anchor`
    /// once the commit removes it, so the delete is refused as it is for a stored one (ADR-0199 D2).
    pub(crate) fn refuse_delete_of_anchor_over_creates(
        &self,
        anchor: &str,
        principal: &Principal,
        created: &BTreeSet<String>,
        departing: &BTreeSet<String>,
    ) -> std::result::Result<(), InvokeError> {
        let anchor = anchor.trim_matches('/');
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
                if stores_governing_anchor(&attrs) {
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

    /// Walk the stored objects strictly below `anchor` in path order. A row is governed by `anchor`
    /// when it stores no `$policy` and no marked anchor lies between the two. A parent sorts before
    /// its children, so every nearer anchor of a row has been seen when the row is reached. A
    /// descendant whose `$policy` does not parse stores one and is not counted; it is no anchor
    /// either, so what lies below it still is.
    fn first_governed_below(
        &self,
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
                let (rows, covered) = self.store.load_rows(asked, LOAD_BYTES, deadline).map_err(fault)?;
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
                    if let Some(row) = row.filter(|r| r.attrs.contains_key("$policy")) {
                        if stores_governing_anchor(&row.attrs) {
                            nearer.insert(path.trim_matches('/').to_string());
                        }
                        continue;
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
