//! The ancestor-creation guard's decision (restact#292): one admission function every creating
//! site calls, after its full write authorization and before its commit.

use super::*;
use crate::ancestry_guard::{claim_detail, AncestryGuard, CreateOrigin, CLAIM_CODE};
use crate::store::{check_probe_deadline, is_probe_timeout, probe_deadline, probe_row_is_foreign, Probe, ProbeDeadline, FOREIGN_DESCENDANT_BOUND};
use crate::telemetry::facade::TARGET_ANCESTRY;

/// What the walks found.
enum Finding {
    Clear,
    Foreign { kind: &'static str, path: String, owner: Option<String> },
    Bound,
    /// Something foreign lies below, but the operator exemption covers it.
    Exempted,
}

impl ExecCtx {
    /// Admit or refuse the creation of `path` by `principal`. `creates` is the site's own
    /// "this write births the object" local. Off, or not a creation: always admitted.
    ///
    /// Called under the object's write lock, after the site's complete authorization.
    pub(crate) fn admit_creation(
        &self,
        path: &str,
        principal: &Principal,
        creates: bool,
        origin: CreateOrigin,
        site: &str,
    ) -> std::result::Result<(), InvokeError> {
        self.admit_creation_pending(path, principal, creates, origin, site, 0)
    }

    /// [`Self::admit_creation`] for a site that buffers its writes: `pending` is how many other
    /// objects this invocation has already staged for creation under the same principal, which the
    /// owner's count has not seen yet.
    pub(crate) fn admit_creation_pending(
        &self,
        path: &str,
        principal: &Principal,
        creates: bool,
        origin: CreateOrigin,
        site: &str,
        pending: u64,
    ) -> std::result::Result<(), InvokeError> {
        if creates {
            // The count comes first: it is a cheap read, and a creation over the cap is refused
            // whatever lies below the path.
            self.check_object_count(path, principal, pending)?;
        }
        if !creates || !self.ancestry_guard.is_on() {
            return Ok(());
        }
        let exempt = matches!(origin, CreateOrigin::Request { operator_exempt: true, .. });
        let finding = self.find_foreign_below(path, principal, exempt)?;
        let who = principal.label();
        let x = crate::egress::escape_field(path);
        let at = crate::egress::escape_field(site);
        let who_e = crate::egress::escape_field(who);
        match finding {
            Finding::Clear => Ok(()),
            Finding::Exempted => {
                tracing::info!(
                    target: TARGET_ANCESTRY,
                    "ancestor-claim: exempt create of '{x}' by sub:{who_e}"
                );
                Ok(())
            }
            Finding::Foreign { kind, path: p, owner } => {
                let p = crate::egress::escape_field(&p);
                let o = crate::egress::escape_field(owner.as_deref().unwrap_or("(none)"));
                let note = match origin {
                    CreateOrigin::Request { signal_absent: true, .. } => " (operator signal absent)",
                    _ => "",
                };
                tracing::warn!(
                    target: TARGET_ANCESTRY,
                    "ancestor-claim: refused create of '{x}' by {who_e} at {at}: first foreign {kind} '{p}' owned by {o}{note}"
                );
                Err(InvokeError::Refused { code: CLAIM_CODE.into(), detail: claim_detail(path) })
            }
            Finding::Bound => {
                let note = match origin {
                    CreateOrigin::Request { signal_absent: true, .. } => " (operator signal absent)",
                    _ => "",
                };
                tracing::warn!(
                    target: TARGET_ANCESTRY,
                    "ancestor-claim: refused create of '{x}' by {who_e} at {at}: check limit reached ({FOREIGN_DESCENDANT_BOUND} own objects and definitions visited, none foreign){note}"
                );
                Err(InvokeError::Refused { code: CLAIM_CODE.into(), detail: claim_detail(path) })
            }
        }
    }

    /// The advisory per-owner object-count check: refuse a creation that would carry the row's
    /// owner (the principal's label, which is what the creating write stamps as `$owner`) past the
    /// store's cap, counting `pending` creations staged but not yet written. Free when no cap is
    /// set. The store's own check at the write is the authoritative one; this one lets the caller
    /// be refused before the ancestor probe, and a guest see the refusal at the call.
    pub(crate) fn check_object_count(
        &self,
        path: &str,
        principal: &Principal,
        pending: u64,
    ) -> std::result::Result<(), InvokeError> {
        let Some(cap) = self.store.object_cap() else { return Ok(()) };
        let held = self
            .store
            .owner_object_count(principal.label())
            .map_err(|e| super::data::store_fault(path, "read", &e))?;
        if held.saturating_add(pending) >= cap {
            return Err(InvokeError::Quota(crate::quota::QuotaHit::objects()));
        }
        Ok(())
    }

    /// Definitions first (one store listing by route prefix), then the stored objects with what is left of the
    /// bound. Under the operator exemption only an orphan definition counts; the object walk
    /// still runs so the exemption is logged only when it mattered.
    ///
    /// The walks end by the tightest deadline in reach (a verb frame's wall, set by its call site, the
    /// tree's, a worker's, the request's), so a slow store cannot outlive the caller's wall. A passed
    /// deadline is `Timeout`, never a store fault, and the caller refuses the creation (ADR-0118).
    fn find_foreign_below(
        &self,
        path: &str,
        principal: &Principal,
        exempt: bool,
    ) -> std::result::Result<Finding, InvokeError> {
        let found = self.walk_foreign_below(path, principal, exempt);
        if matches!(found, Err(InvokeError::Timeout)) {
            // Only this path says a write's `timeout` is the probe's, so only it traps the guest.
            note_probe_timeout();
        }
        found
    }

    fn walk_foreign_below(
        &self,
        path: &str,
        principal: &Principal,
        exempt: bool,
    ) -> std::result::Result<Finding, InvokeError> {
        let owner = principal.subject.as_deref();
        let deadline = [probe_deadline(), lazy_deadline()].into_iter().flatten().min();
        let _scope = ProbeDeadline::enter(deadline);
        let timed_out = || check_probe_deadline().map_err(|_| InvokeError::Timeout);
        let mut visited = 0usize;
        let mut exempted = false;
        if self.ancestry_guard == AncestryGuard::ObjectsAndDefinitions {
            timed_out()?;
            let mut defs = self.definitions_at_or_below(path)?;
            defs.sort();
            for (route, anchor, def_owner) in defs {
                timed_out()?;
                if visited >= FOREIGN_DESCENDANT_BOUND {
                    return Ok(Finding::Bound);
                }
                visited += 1;
                if !probe_row_is_foreign(Some(&def_owner), owner) {
                    continue;
                }
                if exempt && !self.is_orphan_definition(&anchor, path, &def_owner)? {
                    exempted = true;
                    continue;
                }
                return Ok(Finding::Foreign { kind: "definition", path: route, owner: Some(def_owner) });
            }
        }
        let left = FOREIGN_DESCENDANT_BOUND - visited;
        let hit = |f: Finding| if exempt { Finding::Exempted } else { f };
        timed_out()?;
        match self.store.probe_foreign_descendant(path, owner, left) {
            Ok(Probe::None) if exempted => Ok(Finding::Exempted),
            Ok(Probe::None) => Ok(Finding::Clear),
            Ok(Probe::Foreign { path, owner }) => Ok(hit(Finding::Foreign { kind: "object", path, owner })),
            Ok(Probe::BoundReached) => Ok(hit(Finding::Bound)),
            Err(e) if is_probe_timeout(&e) => Err(InvokeError::Timeout),
            Err(e) => Err(super::data::store_fault(path, "read", &e)),
        }
    }

    /// Every uploaded definition anchored at `path` or below, as `(route, anchor, owner)`, read
    /// from the store so a definition this node has not loaded yet counts.
    fn definitions_at_or_below(
        &self,
        path: &str,
    ) -> std::result::Result<Vec<(String, String, String)>, InvokeError> {
        let want = crate::registry::split_segments(path).join("/");
        let below = format!("{want}/");
        let recs = self
            .store
            .deployments_anchored_under(path)
            .map_err(|e| super::data::store_fault(path, "read", &e))?;
        Ok(recs
            .into_iter()
            .filter_map(|r| {
                let anchor = crate::registry::concrete_ancestor(&r.route)?;
                (anchor == want || anchor.starts_with(&below)).then_some((r.route, anchor, r.owner))
            })
            .collect())
    }

    /// An orphan definition: its anchor object is absent (including the object being created) or
    /// owned by someone other than the definition's owner.
    fn is_orphan_definition(
        &self,
        anchor: &str,
        creating: &str,
        def_owner: &str,
    ) -> std::result::Result<bool, InvokeError> {
        if anchor == creating {
            return Ok(true);
        }
        let attrs = self
            .store
            .get_attrs(anchor)
            .map_err(|e| super::data::store_fault(anchor, "read", &e))?;
        Ok(!crate::ancestry_guard::anchor_owned_by(&attrs, def_owner))
    }
}
