//! The object data plane (the noun; ADR-0023).
//!
//! Reading and writing a bare object's instance-scoped attributes over REST
//! (`GET`/`PUT /act/<obj>`), honoring per-property scope/ACL/`final`, object
//! ownership (`$owner`), and the per-object size caps. The shared scope/ACL
//! decision logic lives in `super::props`; the I/O lifecycle is owned here.

use super::anchor_delete::{open_to_all, DeleteGuard};
use super::creation::{Admitted, BlobCharge, Creation, SizedRow, ADMISSION, AUTHORITY};
use super::governor_hold::{takes_from_above, MetHidden};
use super::*;
mod inherit_pass;
pub(super) mod settle;
use crate::ancestry_guard::CreateOrigin;
use crate::policy::{allow_list_admits, Decision, Publishing, Subject};
use crate::site_checks::judge::{PageChecks, RowVerdict};
use crate::store::AttrsExt;
use crate::telemetry::facade::TARGET_MGMT;
use inherit_pass::{Ask, Keep, Pass, PassError, Projection};
use settle::{settle, settle_from, settle_read, settle_row, Turn};
use std::borrow::Cow;
use std::collections::BTreeSet;
use zeroize::Zeroizing;

/// An invocation tree's in-flight binary bytes for one owner at one path (ADR-0152 D3): `net` is
/// `through - credit`, `staged` is whether the tree already accounts the path's committed blob
/// (staging it with the charge credited, or having committed it itself), so the base is 0. Else `row` is what
/// the tree knows the stored row costs, when it has written or staged there. `above` is what the trees that
/// fired this one have staged and not stored.
#[derive(Clone, Copy, Default)]
pub(crate) struct Inflight {
    pub(crate) net: i128,
    pub(crate) staged: bool,
    pub(crate) row: Option<u64>,
    pub(crate) above: i128,
}

/// The tree's [`Inflight`] for an owner label; a request outside any tree has none.
pub(crate) type InflightOf<'a> = &'a dyn Fn(&str) -> Inflight;

pub(crate) fn no_inflight(_: &str) -> Inflight {
    Inflight::default()
}

/// The owner a binary write's row has after the write: the stored `$owner`, or the caller on a
/// create; none for a legacy ownerless row, which is not counted.
pub(crate) fn blob_row_owner(current: &crate::store::Attrs, principal: &Principal) -> Option<String> {
    match current.str_of("$owner") {
        Some(o) => Some(o.to_string()),
        None if current.is_empty() => Some(principal.label().to_string()),
        None => None,
    }
}

/// Record `path` in the current HTTP request's ADR-0083 read-set collector, if this
/// call is running inside a verb invocation that has a live [`crate::request`]
/// context. A no-op otherwise — a lifecycle hook / schedule / subscription firing
/// (no HTTP request), and the plain data-plane `GET /act` listing, which shares
/// `query_objects_capped` with the verb-tier `object.query` (ADR-0071) but never
/// runs inside [`crate::request::with_request`]. Called only from the `object`
/// CAPABILITY's read surfaces (`bound_read_allowed`, `buffered_prop_read_checked`, `object_get_at_in`,
/// `object_get_blob_checked`, `object_shape` and its listed children, and per-row from the query core) — never from
/// the lower-level cores those share with the data plane (`read_object`,
/// `object_get_repr`), so a plain data-plane GET is never recorded even on the rare
/// path where it WOULD run inside a request context.
fn observe_read(path: &str) {
    if let Some(r) = crate::request::current() {
        r.record_read(path);
    }
}

/// The log label of a write's origin (the `at` field of the operator log line).
fn origin_site(origin: CreateOrigin) -> &'static str {
    match origin {
        CreateOrigin::Request { .. } | CreateOrigin::Seed => "request write",
        CreateOrigin::VerbFrame => "verb write",
    }
}

/// ADR-0087 D8: a coarse, metadata-safe outcome label for an audit record —
/// tells apart an authorization denial, another refusal of the caller's
/// request, a backend-unreachable failure and a plain host fault, WITHOUT ever including the error's own detail
/// string (which is safe today — no `InvokeError` message this mediation
/// produces ever carries the value — but this keeps the audit surface immune
/// to that becoming true by accident in some future edit).
fn audit_outcome(e: &InvokeError) -> &'static str {
    match e {
        InvokeError::Forbidden(_) | InvokeError::PropertyForbidden(_) | InvokeError::Unauthorized => "denied",
        InvokeError::NotFound => "not-found",
        // The cascade of a delete reports a store that refused as a `503` of this variant.
        InvokeError::Refused { code, .. } if crate::http_util::restact_status_for(code).is_server_error() => {
            "backend-error"
        }
        InvokeError::PreconditionFailed(_)
        | InvokeError::BadRequest(_)
        | InvokeError::BadParameter { .. }
        | InvokeError::TooLarge(_)
        | InvokeError::PropertyFinal(_)
        | InvokeError::Quota(_)
        | InvokeError::BlockedByVerbs { .. }
        | InvokeError::Refused { .. } => "refused",
        InvokeError::Unavailable(m) if m.starts_with(crate::wasm_exec::EVENT_LOG_REFUSAL) => "event-log-error",
        InvokeError::Unavailable(_) => "backend-error",
        _ => "error",
    }
}

impl WasmtimeExecutor {
    // ---- Object data plane (the noun; ADR-0023) ----------------------------

    /// Read the instance-scoped data of a bare object as a name→value map,
    /// filtered to the properties `principal` may read (per-property ACL; an
    /// undeclared property defaults to public-read). `None` if the object has no
    /// stored data, or its path is not client-addressable. `shared`-scoped
    /// declared properties live under a separate `@shared/<def>` key and are NOT
    /// part of a concrete object's representation, so they are excluded here.
    #[cfg(test)]
    pub fn object_get(&self, object_path: &str, principal: &Principal) -> Option<crate::store::Attrs> {
        // A store fault reads as absent, which only a test may accept.
        self.ctx.read_object_checked(object_path, principal).ok().flatten()
    }

    /// Every client-addressable object path that has stored data, sorted (ADR-0028).
    /// Superseded for callers by `query_objects` (the ordered/ACL listing primitive);
    /// retained for the addressability-filter unit tests, which drive the
    /// `ExecCtx::object_paths` core through this thin wrapper.
    #[cfg(test)]
    pub fn object_paths(&self) -> Vec<String> {
        self.ctx.object_paths_checked().unwrap_or_default()
    }

    /// Ordered, prefix-scoped, ACL-filtered object query (the Collections query
    /// conventions; backs the native `query` capability). Delegates to
    /// the [`ExecCtx::query_objects`] core on the listing plane; the token is sealed
    /// (ADR-0071 A1).
    #[allow(clippy::too_many_arguments)]
    pub fn query_objects(
        &self,
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: usize,
        token: Option<&str>,
        principal: &Principal,
    ) -> Result<(Vec<crate::store::QueryObject>, Option<String>), PageTokenError> {
        self.ctx.query_objects(TokenPlane::Listing, prefix, order_by, descending, predicate, limit, token, principal)
    }

    /// Test-only: `query_objects` with an explicit candidate-scan cap, to exercise the
    /// short-page-with-cursor DoS bound (review Perf-C1) without seeding 10k objects.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn query_objects_capped(
        &self,
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: usize,
        token: Option<&str>,
        principal: &Principal,
        max_scan: usize,
    ) -> Result<(Vec<crate::store::QueryObject>, Option<String>), PageTokenError> {
        self.ctx.query_objects_capped(
            TokenPlane::Listing,
            prefix,
            order_by,
            descending,
            predicate,
            limit,
            token,
            principal,
            max_scan,
        )
    }

    /// Store binary `bytes` (with `content_type`) as object `path`'s representation
    /// (ADR-0053). Delegates to [`ExecCtx::object_put_blob`]. `pre` is the
    /// data-plane `If-Match` / `If-None-Match` pair, evaluated against the blob's
    /// ETag under the object's write lock after the write authorization gate. Test-only: it
    /// passes the default creation origin; production writes go through `object_put_blob_origin`.
    #[cfg(test)]
    pub fn object_put_blob(
        &self,
        path: &str,
        principal: &Principal,
        content_type: &str,
        bytes: Vec<u8>,
        pre: Option<crate::Preconditions>,
    ) -> std::result::Result<bool, InvokeError> {
        self.ctx.object_put_blob(path, principal, content_type, bytes, pre, CreateOrigin::REQUEST)
    }

    /// `object_put_blob` with the request's creation-exemption status. The entry for the data
    /// plane and `RouteExecutor`: the store charges the stored bytes to the row's `$owner` before
    /// the reaction runs (ADR-0152).
    pub fn object_put_blob_origin(
        &self,
        path: &str,
        principal: &Principal,
        content_type: &str,
        bytes: Vec<u8>,
        pre: Option<crate::Preconditions>,
        origin: CreateOrigin,
    ) -> std::result::Result<bool, InvokeError> {
        self.ctx.object_put_blob(path, principal, content_type, bytes, pre, origin)
    }

    /// Read object `path`'s binary representation `(content_type, bytes)`, ACL-gated. A store fault (503)
    /// or a dangling or corrupt ref (500) is `Err` (restact#999); absent or read-denied is `Ok(None)`.
    pub fn object_get_blob_checked(
        &self,
        path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<(String, Vec<u8>)>, InvokeError> {
        self.ctx.object_get_blob_checked(path, principal)
    }

    /// ADR-0083 half 1 disclosure filter: could `principal` read `path` directly
    /// right now (a `GET /act/<path>` would `200`, not `404`)? Used at response-
    /// header emission time (`invoke.rs`) to filter an invocation's raw, host-
    /// observed read-set down to what the REQUESTING principal — as opposed to a
    /// `runs_as=owner` invocation's actual runtime principal — is allowed to know
    /// even exists. `Err` is a store fault.
    pub(crate) fn object_directly_readable_checked(
        &self,
        path: &str,
        principal: &Principal,
    ) -> std::result::Result<bool, InvokeError> {
        self.ctx.object_directly_readable_checked(path, principal)
    }

    /// See [`ExecCtx::object_write_allowed_checked`].
    pub(crate) fn object_write_allowed_checked(
        &self,
        path: &str,
        principal: &Principal,
    ) -> std::result::Result<bool, InvokeError> {
        self.ctx.object_write_allowed_checked(path, principal)
    }

    /// The `readers:<path>` resolver entry (ADR-0108 D7); see `ExecCtx::readers_can_read`.
    pub fn readers_can_read(&self, path: &str, principal: &Principal) -> Decision {
        self.ctx.readers_can_read(path, principal)
    }

    /// restact#205: see [`crate::executors::Executor::object_governance_fault`].
    pub(crate) fn object_governance_fault(&self, path: &str) -> bool {
        self.ctx.object_governance_fault(path)
    }

    /// Single-read object representation (binary | JSON | absent) for a data-plane GET.
    pub fn object_get_repr(&self, path: &str, principal: &Principal) -> crate::executors::ObjectRepr {
        self.ctx.object_get_repr(path, principal)
    }

    /// Merge `incoming` into a bare object's instance-scoped data, honoring each
    /// property's write ACL, `final`, and scope, plus per-object size caps and
    /// the caller's quota. Held under the object's per-key lock so the
    /// read-modify-write is atomic.
    ///
    /// `pre` carries the data-plane `If-Match` / `If-None-Match` preconditions
    /// (`None` = unconditional). They are evaluated against the object's
    /// caller-readable representation INSIDE the write lock, after the write
    /// authorization gates (RFC 9110 13.2.1: a caller who may not write gets `403`,
    /// never a `412` that would reveal whether the object exists), so the check and
    /// the write it guards are one atomic compare-and-swap (ADR-0061): two racing
    /// conditional PUTs resolve to one success and one `PreconditionFailed`
    /// (412), and `If-None-Match: *` is a create-only write.
    pub fn object_put(
        &self,
        object_path: &str,
        principal: &Principal,
        incoming: crate::store::Attrs,
        pre: Option<crate::Preconditions>,
    ) -> std::result::Result<bool, InvokeError> {
        self.object_put_origin(object_path, principal, incoming, BTreeSet::new(), pre, CreateOrigin::REQUEST)
    }

    /// [`Self::object_put`] for a request whose operator-exemption status the edge decided.
    pub fn object_put_origin(
        &self,
        object_path: &str,
        principal: &Principal,
        incoming: crate::store::Attrs,
        removals: BTreeSet<String>,
        pre: Option<crate::Preconditions>,
        origin: CreateOrigin,
    ) -> std::result::Result<bool, InvokeError> {
        refuse_over_cap(object_path)?;
        // Reserved internal keys are not writable through the data plane
        // (review C1: a `PUT /act/@shared/<def>` would forge component-private
        // shared state, bypassing the declaring property's ACL/`final`).
        if !is_addressable_object_path(object_path) {
            return Err(InvokeError::Forbidden("object path is empty or uses the reserved '@' namespace".into()));
        }
        // NOTE: per-tenant quota metering for client data-plane writes is applied
        // at the HTTP layer (`data_plane_op`), NOT here — host-initiated seeding
        // (`seed.rs`) calls this method directly and must not consume a
        // tenant's quota.
        // ADR-0100 D4: `restact.store.op` is minted inside the shared core
        // (`write_object_props_held`), which the verb tier's writes use too.
        self.ctx.write_object_props_as(
            object_path,
            principal,
            incoming,
            &removals,
            false,
            pre.map(WritePrecondition::Http),
            origin,
            0,
        )
    }

    /// `object.set-at-if` (ADR-0061, feature `object-cas`) reached from OUTSIDE
    /// the `wasm_exec` module tree — a thin wrapper over
    /// [`ExecCtx::object_set_at_if`], the same relationship [`Self::object_put`]
    /// has to `write_object_props_as`. Added for ADR-0095 D6's budget
    /// plane (`budget.rs`): its concurrency tests drive the embedder's
    /// exact writer shape (a verb-tier `set-at-if` retry loop on the single
    /// `totals` property) to prove it serializes against the host's own
    /// `object_put`+`If-Match` writes under the SAME per-object write lock.
    /// `#[cfg(test)]`-gated (mirrors [`Self::ctx`]'s own gating): `budget.rs`'s
    /// own PRODUCTION functions call `ExecCtx::object_set_at_if` directly (they
    /// hold `&ExecCtx`, never a `WasmtimeExecutor`) — this wrapper exists only
    /// for test setup convenience, so it stays test-only rather than shipping
    /// as unreachable production surface.
    #[cfg(test)]
    pub(crate) fn object_set_at_if(
        &self,
        path: &str,
        name: &str,
        value: serde_json::Value,
        expected: Option<serde_json::Value>,
        principal: &Principal,
    ) -> std::result::Result<(), InvokeError> {
        self.ctx.object_set_at_if(path, name, value, expected, principal, 0).map(|_| ())
    }

    /// ADR-0109 D10: see [`crate::executors::Executor::object_provenance`].
    pub fn object_provenance(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<serde_json::Value>, InvokeError> {
        self.ctx.object_provenance(object_path, principal)
    }

    /// The caller's own object-level access, for `GET /act/<obj>?meta=access`: see [`ExecCtx::object_access`].
    pub fn object_access(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<crate::executors::ObjectAccess>, InvokeError> {
        self.ctx.object_access(object_path, principal)
    }

    /// ADR-0094 D1 rule 1: the object's OWN stored `$policy` string, or `None`
    /// when it has none — see the trait doc on
    /// [`crate::executors::Executor::object_own_policy_raw`] for why this is
    /// host-internal and deliberately does NOT resolve an inherited policy.
    pub fn object_own_policy_raw(&self, object_path: &str) -> std::result::Result<Option<String>, InvokeError> {
        self.ctx.object_own_policy_raw(object_path)
    }

    /// The read-boundary advisory for a `get`/`list` accessor route: the object read
    /// it fronts (the object, or the baseline an instance gets) against the verb's `execute`. Every
    /// object consulted must be one `caller` manages, and an absent, refused or unreadable one looks
    /// the same, so the outcome reveals nothing the caller could not already read via `?meta=policy`.
    pub fn accessor_read_advisory(
        &self,
        route: &str,
        caller: &Principal,
        anonymous_only: bool,
    ) -> Option<crate::executors::AccessorAdvisory> {
        use crate::executors::{AccessorAdvisory, AccessorTarget, AccessorVerb};
        use crate::policy::{read_atoms, read_gap, ReadAtom};
        let (obj, name) = split_route(route);
        if !crate::GET_ACCESSORS.contains(&name) {
            return None;
        }
        let verb = if name == "get" { AccessorVerb::Get } else { AccessorVerb::List };
        // The warning discloses the verb's `execute`, so it goes only to a caller who may read the
        // verb's policy (`GET .../policy`: read or manage), not to one who merely holds `write`.
        let pol = self.verb_policy(route)?;
        let resolver: &dyn crate::policy::ReadersResolver = &self.ctx;
        if !(pol.allows(crate::policy::Action::Read, caller, resolver).admits()
            || pol.allows(crate::policy::Action::Manage, caller, resolver).admits())
        {
            return None;
        }
        let segs: Vec<&str> = obj.split('/').filter(|s| !s.is_empty()).collect();
        let is_wild = |s: &str| s.starts_with('{') && s.ends_with('}');
        let wild = segs.iter().filter(|s| is_wild(s)).count();
        let inherit = self.ctx.policy_inheritance;
        // An object with no policy is read by its own owner, who may be anyone, and by everyone where nobody owns
        // it, so only a verb everyone may execute covers it.
        let default_read = || vec![ReadAtom::Everyone];

        let (r, target): (Vec<ReadAtom>, AccessorTarget) = if wild == 0 && !segs.is_empty() {
            (self.managed_read_atoms(obj, caller)?, AccessorTarget::Object)
        } else if segs.is_empty() || wild > 1 || !segs.last().is_some_and(|s| is_wild(s)) {
            // A root accessor, or a wildcard before the last segment: under inheritance the governing
            // anchor may sit under a wildcard, so the baseline is indeterminate.
            if inherit {
                return None;
            }
            (default_read(), AccessorTarget::Instance)
        } else if !inherit {
            (default_read(), AccessorTarget::Instance)
        } else {
            match crate::registry::concrete_ancestor(route) {
                None => (default_read(), AccessorTarget::Instance),
                Some(c) => {
                    self.managed_read_atoms(&c, caller)?;
                    // The walk starts at the strict ancestors of its argument, so a child of `c`
                    // covers `c` itself.
                    let anchor = self.ctx.nearest_marked_anchor(&format!("{c}/_")).ok()?;
                    match anchor {
                        Some((a, _)) => (self.managed_read_atoms(&a, caller)?, AccessorTarget::Instance),
                        None => (default_read(), AccessorTarget::Instance),
                    }
                }
            }
        };

        let mut readers = 0usize;
        let mut e: Vec<ReadAtom> = Vec::new();
        for sub in &pol.execute {
            match sub {
                Subject::Readers(q) => {
                    readers += 1;
                    if readers > 8 {
                        return None;
                    }
                    if let Some(q_atoms) = self.managed_read_atoms(q, caller) {
                        e.extend(q_atoms);
                    }
                }
                other => e.extend(read_atoms(std::slice::from_ref(other), &pol.owner, None)),
            }
        }
        read_gap(&r, &e, anonymous_only).then_some(AccessorAdvisory { verb, target })
    }

    /// The effective object `read` of `path` as atoms, only when `path` exists, resolves and `caller`
    /// holds its manage authority (the effective `write` policy); `None` otherwise.
    fn managed_read_atoms(&self, path: &str, caller: &Principal) -> Option<Vec<crate::policy::ReadAtom>> {
        if !is_addressable_object_path(path) {
            return None;
        }
        let attrs = self.ctx.store.get_attrs(path).ok()?;
        if attrs.is_empty() {
            return None;
        }
        let eff = self.ctx.effective_object_policy(path, &attrs);
        if matches!(eff.source, PolicySource::Unresolvable) || !eff.allows_write(caller) {
            return None;
        }
        // What `inherited` stands for is the word of folders the caller may not manage.
        if !eff.read_above().is_empty() {
            return None;
        }
        Some(eff.read_atoms())
    }

    /// The object's owner (`$owner`), or `None` if unset / the object has no data.
    /// Host-side ACL helper for `DELETE /act/<obj>`, mirroring the ownership rule
    /// `object_put` enforces on undeclared writes (the first writer owns it).
    pub fn object_owner(&self, object_path: &str) -> std::result::Result<Option<String>, InvokeError> {
        self.ctx.object_owner(object_path)
    }

    /// Read a bare object's effective object-level policy (`$policy`, ADR-0031) for
    /// the metadata channel `GET /act/<obj>?meta=policy`. `$policy` is never part of
    /// the representation (filtered in `object_get`), so this is the read-back path.
    ///
    /// **Manage-authority gate:** only whoever may *set* `$policy` may read it
    /// ([`ExecCtx::may_set_policy`]: the governing anchor's owner, else the object's own
    /// owner), with no `write` grant involved. A denial — and a non-existent object
    /// — return `None` (the handler maps that to `404`), so the read is
    /// absent-indistinguishable: no existence or authorization oracle, matching the
    /// object read gate. The returned record is the **effective** policy (defaults
    /// filled for any dimension `$policy` left unset) rendered back to wire tokens.
    pub fn object_policy(
        &self,
        object_path: &str,
        principal: &Principal,
        raw: bool,
    ) -> std::result::Result<Option<crate::executors::PolicyReadback>, InvokeError> {
        self.ctx.registry.judged(|| -> std::result::Result<_, InvokeError> {
            if !is_addressable_object_path(object_path) {
                return Ok(None);
            }
            let attrs = self.ctx.store.get_attrs(object_path).map_err(|e| store_fault(object_path, "read", &e))?;
            // A non-existent object (no stored attrs) is indistinguishable from a denied
            // read: both `None` → 404.
            if attrs.is_empty() {
                return Ok(None);
            }
            // The object's OWN owner (the `owner` field of the read-back), independent
            // of who governs it.
            let owner = attrs.str_of("$owner").unwrap_or("anonymous").to_string();
            // The gate is the same for the raw and the effective view.
            let eff = self
                .ctx
                .effective_object_policy_checked(object_path, &attrs)
                .map_err(|_| InvokeError::Unavailable("the governing policy could not be resolved".to_string()))?;
            if matches!(eff.source, PolicySource::Unresolvable) {
                return Ok(None); // handler: `object_governance_fault` -> 503
            }
            // ADR-0100 D4: `restact.policy` — the `$policy` read's manage-authority gate, mirroring
            // `check_object_write`'s span for the same authority.
            let policy_span = crate::telemetry::facade::policy_span();
            let _policy_entered = policy_span.enter();
            let manage_allowed = self.ctx.may_set_policy(object_path, &attrs, principal)?;
            if manage_allowed {
                crate::telemetry::facade::record_policy_allow(&policy_span);
            } else {
                crate::telemetry::facade::record_policy_deny(
                    &policy_span,
                    crate::telemetry::facade::PolicyDenyReason::Policy,
                );
            }
            drop(_policy_entered);
            if !manage_allowed {
                return Ok(None);
            }
            let mut record = if raw {
                // `raw=1` (ADR-0034): the members the object's own `$policy` sets, so a
                // manager can tell a default from a value somebody chose. Without a
                // parseable `$policy` of its own the record is empty.
                attrs
                    .get("$policy")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|s| serde_json::from_str::<crate::store::ObjectPolicyRecord>(s).ok())
                    .unwrap_or_default()
            } else {
                // The EFFECTIVE policy (defaults filled), rendered back to wire tokens;
                // `from_policy` drops any `Subject::Never` so a corrupt stored token
                // never surfaces as the non-round-trippable literal `"never"`.
                let mut record = crate::store::ObjectPolicyRecord::from_policy(&eff.policy);
                if let Some(read) = eff.handed.as_ref().and_then(|h| h.read.as_ref()) {
                    record.read = crate::policy::render_subjects(read);
                }
                let list = match &eff.handed {
                    Some(handed) => handed.list.as_ref(),
                    None => eff.list.as_ref(),
                };
                record.list = list.map(|list| crate::policy::render_subjects(list));
                record
            };
            // The effective view names who may publish only where there is a topic (ADR-0223 D10).
            if !raw && self.ctx.events_enabled {
                let Ok(list) = eff.publish_list() else {
                    return Ok(None); // as for an unresolvable source
                };
                record.publish = Some(list.unwrap_or_else(|| self.ctx.publish_default.as_ref().clone()));
            }
            // The additive `source` field (ADR-0062) reports governance: `"self"`,
            // `"default"`, or the governing anchor's path. Emitted ONLY when the
            // feature is enabled, so `?meta=policy` output is byte-identical when off.
            let source = if self.ctx.policy_inheritance {
                Some(match &eff.source {
                    PolicySource::SelfPolicy => "self".to_string(),
                    PolicySource::Default => "default".to_string(),
                    PolicySource::Inherited(p) => p.clone(),
                    PolicySource::Unresolvable => return Ok(None), // returned above
                })
            } else {
                None
            };
            let handed = eff.handed.as_ref();
            let read_from = handed.filter(|h| h.read.is_some()).map(|h| h.path.clone());
            let list_from = handed.filter(|h| h.list.is_some()).map(|h| h.path.clone());
            Ok(Some(crate::executors::PolicyReadback { owner, record, source, read_from, list_from }))
        })?
    }

    /// Delete a bare object's stored data (the noun; `DELETE /act/<obj>`). In a
    /// COUPLED object-binding mode (`CascadeMode::Cascade`, ADR-0030) the object is the
    /// entity that owns its verbs, so also remove every uploaded definition ANCHORED
    /// at this concrete path (`Store::deployments_anchored_under`: the verbs bound to it
    /// and the `{id}` patterns beneath it, never a native default and never an
    /// ancestor's pattern, which would orphan sibling instances) and the shared state
    /// those definitions declared.
    ///
    /// **Fail-closed (SEC-2):** the cascade is NOT an authority escalation. Before
    /// removing anything it verifies `principal` may delete EVERY anchored definition
    /// — the same `manage` (owner-only) authority a direct `DELETE :verb/code`
    /// requires (ADR-0060 D3) — and refuses the whole delete (`Forbidden`) if any
    /// verb is not the caller's to remove. So an object owner cannot cascade away a
    /// verb they do not own. The check + the cascade + the data delete all run
    /// under the object's per-key lock, so the decision can't race a
    /// concurrent mutation (SEC-6 / TOCTOU). A deploy of a definition anchored at this
    /// object, under a coupled object-binding mode, takes the same object lock
    /// (`management.rs`, before its verb key), so a deploy and this delete serialize: the
    /// definition is either listed here, or the deploy sees the object gone and is
    /// refused (strict). Under `implicit` binding a deploy takes no object lock, since it
    /// needs no object.
    pub fn object_delete(
        &self,
        object_path: &str,
        principal: &Principal,
        mode: CascadeMode,
        pre: Option<&crate::Preconditions>,
    ) -> std::result::Result<(), InvokeError> {
        self.ctx.object_delete_as(object_path, principal, mode.for_request(pre), pre)
    }

    /// ADR-0087 D4: the secrets mount's `seal`, its create and rotate. `value` forwards to the configured backend
    /// (bumping its version) and is zeroized; the object write that lands carries metadata only (R1).
    ///
    /// Routes through the SAME per-object write lock, creation-admission gate and manage-tightening checks an ordinary
    /// `$policy`-bearing PUT would clear (`check_creation_gate`, `authorize_policy_write`, `check_object_write`), so
    /// ACL, governed creation (a creation self-anchors, and a marked anchor makes it a manage act reserved to the
    /// anchor's owner), size caps and lifecycle hooks apply as to any other object write. The execute policy is never
    /// consulted.
    ///
    /// Authorization is decided against a PLACEHOLDER incoming map carrying the real key NAMES (`version`, and
    /// `$policy` on a creation or a legacy policy-less slot) but not the backend-derived values: `check_object_write`
    /// decides on names, so `value` is not forwarded until the write is known to be authorized (R5). The comparison,
    /// the forward and the metadata write sit inside the lock that serializes every writer of this reference.
    ///
    /// Every refusal, the object size cap included, is decided BEFORE the backend write. A caller who may neither read an
    /// existing slot nor write it by its own `$policy` is answered `NotFound`, as for an absent one; a reader who may not
    /// write it gets `Forbidden`.
    /// `if_version` is compared after every authorization gate; see [`check_if_version`].
    pub(crate) fn secret_seal(
        &self,
        object_path: &str,
        principal: &Principal,
        value: Zeroizing<Vec<u8>>,
        if_version: Option<&str>,
        origin: CreateOrigin,
    ) -> std::result::Result<Sealed, InvokeError> {
        refuse_over_cap(object_path)?;
        if !is_addressable_object_path(object_path) {
            return Err(InvokeError::Forbidden("object path is empty or uses the reserved '@' namespace".into()));
        }
        let backend = self
            .ctx
            .secrets_backend
            .clone()
            .ok_or_else(|| InvokeError::Trap("secrets mount is not configured on this host".into()))?;
        let caller = principal.label().to_string();
        let mut was_created = false;
        let mut version = String::new();
        let mut restamp_done = false;
        // What the same write presents at an absent path: a creation always
        // establishes its own `$policy` (the birth record), whether or not this write does,
        // so the answer for a slot the caller may not read is decided by that same rule
        // wherever an anchor does or does not govern the path.
        let hide_probe = crate::store::Attrs::from([
            ("version".to_string(), serde_json::Value::from(String::new())),
            ("$policy".to_string(), serde_json::Value::from(crate::secrets::birth_policy_json())),
        ]);
        let free_check = |_: &crate::store::Attrs| check_if_version(if_version, None, true);
        let free_pre: FreePre<'_> = Some(&free_check);
        // What this write presents at a path with nothing stored.
        let at_empty_path = || Creation {
            incoming: Some(&hide_probe),
            pre: free_pre,
            ..Creation::new(object_path, principal, origin, "secret mount write")
        };
        let answer = || self.ctx.hidden_answer(at_empty_path(), &BTreeMap::new());
        let result = self.ctx.with_hidden_answer(object_path, &answer, &mut |hold, met| {
            let mut fresh = self
                .ctx
                .store
                .get_attrs(object_path)
                .map_err(|e| store_fault(object_path, "read", &e))?;
            // ADR-0111 D1 / restact#275: a birth is an ABSENT object, not an absent
            // `$owner`. A legacy ownerless slot is a rotation and must not be claimed.
            was_created = fresh.is_empty();
            if was_created {
                refuse_new_object_depth(object_path)?;
            }
            restamp_done = false;
            // A slot with NO own `$policy` is stamped owner-only by this write
            // whether it is a birth or not: a slot created before value-less
            // creates were born owner-only (`$owner`, no `$policy`) still
            // inherits the workspace grant, so the first seal
            // closes it. The audit op stays `rotate` for such a write (it is
            // not a birth); an explicit own `$policy` is never clobbered.
            let stamp_policy = was_created || !fresh.contains_key("$policy");
            // Rule 2 is the OWNER's act: only the slot's own `$owner` may stamp a
            // legacy policy-less slot. Otherwise the stamp would lock the real
            // owner out while a planter keeps the power to substitute the value.
            // (The anchor owner can still delete a policy-less slot and recreate it.)
            let restamp = stamp_policy && !was_created;

            // Refusals independent of stored state come first, so they answer alike
            // for an existing slot and an absent path.
            let mut probe = crate::store::Attrs::new();
            write_stateless_refusal(&self.ctx.registry, object_path, &probe)?;

            probe.insert("version".to_string(), serde_json::Value::from(String::new()));
            if stamp_policy {
                probe.insert("$policy".to_string(), serde_json::Value::from(String::new()));
            }

            let (_, missing) = if was_created {
                // Before any backend I/O, so a refused create never rotates the backend.
                let mut creation = at_empty_path();
                self.ctx.admit(AUTHORITY, &mut creation)?;
                creation.governors
            } else {
                let effective = self.ctx.write_policy(object_path, &fresh, principal);
                // A stored slot the caller may neither read nor write by its own `$policy` is judged by the
                // creation rule a write at an absent slot meets (the manage gate below), so both paths
                // reach the same refusal and no state of the stored slot shows through.
                let hidden = !effective.allows_read(principal);
                let gate_stamp = stamp_policy || effective.judged_as_creation(&fresh, principal);

                // Creation-admission (ADR-0062 rule 5 / ADR-0085), exactly as an ordinary PUT. A slot it applies
                // to self-anchors (D6.1): this write stamps its `$policy`.
                let gated = |e: InvokeError| self.ctx.hidden_gate_refusal(object_path, &fresh, principal, false, e);
                let governors = self
                    .ctx
                    .creation_gate_anchor(object_path, &fresh, principal, stamp_policy, false)
                    .map_err(gated)?;
                // After the stateless refusals and the creation gate, in the JSON core's order: an
                // unresolvable policy is a store fault, not a rule the caller can be told about earlier.
                effective.require_resolved().map_err(gated)?;

                // D6.2/D6.3: the SAME manage-tightening gate an ordinary
                // `$policy`-bearing PUT would clear. Evaluated BEFORE any backend I/O.
                // Runs only when this write stamps `$policy` (a legacy policy-less slot, rule 2);
                // a later rotation never does. A caller who may neither read the slot
                // nor write it by its own `$policy` is answered as at an absent one, by these gates too.
                // The hidden presentation alone asks the absent-path question (empty attrs); the stored
                // slot's own owner counts only when this write stamps `$policy`.
                let gate_attrs = if stamp_policy { fresh.clone() } else { crate::store::Attrs::new() };
                let policy_write_authorized = if gate_stamp {
                    self.ctx.authorize_policy_write(object_path, &gate_attrs, principal).map_err(|e| {
                        self.ctx.hide_unreadable(&effective, &fresh, principal, gated(e), || met.refuse())
                    })?
                } else {
                    false
                };

                check_object_write(
                    &self.ctx.registry,
                    object_path,
                    principal,
                    &fresh,
                    &probe,
                    &effective,
                    WriteFlags { policy_write_authorized, pending_create: false },
                )
                .map_err(|e| self.ctx.hide_unreadable(&effective, &fresh, principal, e, || met.refuse()))?;
                drop(effective);

                // Rule 2's owner check runs AFTER the ordinary write gate, so a caller
                // who cannot even write the slot gets that gate's ordinary refusal and
                // never text revealing the slot's unprotected state.
                if restamp && fresh.str_of("$owner") != Some(caller.as_str()) {
                    return Err(InvokeError::Forbidden(
                        "only the owner of an unprotected secret slot may fill it; an ownerless legacy slot cannot be \
filled: delete and recreate the slot as the anchor owner"
                            .into(),
                    ));
                }

                // After every authorization gate and before any backend I/O, so a refused write never rotates it.
                check_if_version(if_version, fresh.str_of("version"), !hidden)?;
                governors
            };

            // The admission rules run after every authorization gate and precondition and before any backend
            // I/O, so a refused write leaves no backend value. The size rule judges the candidate map, the
            // backend-derived members stood in for by their widest forms.
            let mut candidate = fresh.clone();
            candidate.insert("version".to_string(), serde_json::Value::from(u64::MAX.to_string()));
            // The widest instant the fixed-width renderer emits (9999-12-31T23:59:59Z).
            candidate.insert("$create_time".to_string(), serde_json::Value::from(crate::secrets::rfc3339_utc(253_402_300_799)));
            candidate.insert("$update_time".to_string(), serde_json::Value::from(crate::secrets::rfc3339_utc(253_402_300_799)));
            if stamp_policy {
                candidate.insert("$policy".to_string(), serde_json::Value::from(crate::secrets::birth_policy_json()));
            }
            if was_created {
                candidate.entry("$owner".to_string()).or_insert_with(|| caller.clone().into());
            }
            // A birth holds its missing parents before any backend I/O (ADR-0209). It stores its own
            // `$policy`, unmarked, so it has no anchor.
            let mut hold_rule = || {
                if was_created { hold.admit(object_path, None, &missing, false, principal) } else { Ok(true) }
            };
            let mut write = Creation {
                creates: was_created,
                sized: Some(SizedRow { base: &candidate, extra: None, stamps_owner: false }),
                hold: Some(&mut hold_rule),
                ..Creation::new(object_path, principal, origin, "secret mount write")
            };
            if let Admitted::RunAgain = self.ctx.admit(ADMISSION, &mut write)? {
                return Ok(());
            }
            // A verb the server provides starts no host call after its wall-clock limit.
            if crate::wasm_exec::request_deadline().is_some_and(|d| std::time::Instant::now() >= d) {
                return Err(InvokeError::Timeout);
            }

            // Authorized — now forward `value` to the backend (D1/R1).
            let m = backend.put(object_path, &value).map_err(|e| {
                if e.kind() == std::io::ErrorKind::InvalidInput {
                    // `BadRequest` is the data plane's 400; `Refused` would map `invalid-input` to 422.
                    return InvokeError::BadRequest("the secrets backend refuses this slot path".into());
                }
                InvokeError::Unavailable(format!(
                    "secrets backend unreachable for '{object_path}': {e}"
                ))
            })?;

            let mut incoming = crate::store::Attrs::new();
            incoming.insert("version".to_string(), serde_json::Value::from(m.version.to_string()));
            incoming.insert("$create_time".to_string(), serde_json::Value::from(crate::secrets::rfc3339_utc(m.created_at_unix)));
            incoming.insert("$update_time".to_string(), serde_json::Value::from(crate::secrets::rfc3339_utc(m.updated_at_unix)));
            if stamp_policy {
                incoming.insert("$policy".to_string(), serde_json::Value::from(crate::secrets::birth_policy_json()));
            }
            // The value lives only in the backend: drop any `value` member stored before the
            // mount was configured.
            // A binary reference stored before the mount was configured goes the same way; the
            // bytes are reclaimed once nothing else references them (ADR-0151), as after any overwrite that drops `$blob`.
            fresh.remove("value");
            for k in ["$blob", "$blob-type", "$blob-size"] {
                fresh.remove(k);
            }
            let read_props = crate::replay_floor::ReadProps::of(&fresh);
            for (name, val) in &incoming {
                fresh.insert(name.clone(), val.clone());
            }
            if was_created {
                fresh.entry("$owner".to_string()).or_insert_with(|| caller.clone().into());
            }
            // A creation commits the backend value and the object's reference together or
            // neither: any refusal after the backend write purges the value just written (still
            // under the object lock) and reports the original error. A rotation keeps the slot
            // it already had.
            let purge_new = || {
                if was_created {
                    if let Err(pe) = backend.delete(object_path) {
                        tracing::error!(
                            target: crate::telemetry::facade::TARGET_SECRETS,
                            "secrets mount: a creation that failed after its backend write could not purge its backend value for '{}': {pe}",
                            crate::egress::escape_field(object_path)
                        );
                    }
                }
            };
            check_object_size(&fresh).inspect_err(|_| purge_new())?;
            // ADR-0109 D10: the mediated secrets-mount write is a committed
            // mutation too; stamped into the very map `put_attrs` writes.
            crate::provenance::stamp(&mut fresh, principal.subject.as_deref(), crate::delegation::request_actor().as_deref(), was_created);
            // A write that sets the slot's `$policy` changes who may read it, so it carries the replay mark
            // (ADR-0158 D1).
            if stamp_policy {
                self.ctx.stamp_replay_floor(object_path, &mut fresh).inspect_err(|_| purge_new())?;
            } else if read_props.changed_in(&fresh) {
                // So does a member its own `prop:` read matcher names, `version` included (ADR-0158 D11).
                self.ctx.stamp_prop_replay_floor(object_path, &mut fresh).inspect_err(|_| purge_new())?;
            }
            if let Err(e) = self.ctx.store.put_attrs(object_path, &fresh) {
                purge_new();
                return Err(store_fault(object_path, "write", &e));
            }
            version = m.version.to_string();
            restamp_done = restamp;
            publish_write_event(&self.ctx, object_path, was_created, principal.subject.as_deref());
            Ok(())
        });
        // D8: every mediated operation — including denials — gets a
        // metadata-only audit record (never a value, never a value length).
        // The operation label distinguishes a genuine authorization/backend
        // denial from a plain host fault (`Trap`), so the record is honest
        // about WHAT happened without ever naming the material involved.
        // A value write that re-governed a legacy policy-less slot stays
        // `op=rotate` (not a birth) but carries `restamped=true`, so operators
        // can list the slots that had been exposed.
        let op = if was_created { "create" } else { "rotate" };
        let restamped = restamp_done;
        match &result {
            Ok(()) => crate::secrets::audit_restamp(op, object_path, &caller, "ok", restamped),
            Err(e) => crate::secrets::audit_restamp(op, object_path, &caller, audit_outcome(e), false),
        }
        result?;
        // The lock is released BEFORE firing hooks — the same ordering
        // `write_object_props_row` uses, for the same reentrancy reason.
        fire_write_hook(&self.ctx, object_path, was_created, principal);
        Ok(Sealed { created: was_created, version })
    }

    /// ADR-0087 D4/R5: the mediated secrets mount's `DELETE`, one critical
    /// section. Existence, delete authority, the data-plane preconditions, the
    /// backend purge (idempotent: an already-absent key counts as purged, so a
    /// crashed half-delete can complete on retry) and the reference removal all
    /// run under the object's single write lock, so a concurrent rotate or
    /// re-create cannot interleave and the authority is judged against the slot
    /// that is actually removed. Nothing is purged for a request that is not
    /// authorized: a caller who may not read the slot gets `NotFound` (as for an
    /// absent one), a reader who may not delete it gets `Forbidden`, and a failed
    /// precondition leaves the secret intact. The `onDelete` hook (R6) fires after
    /// the lock is released, exactly as for an ordinary object `DELETE`. `cascade` (a coupled
    /// binding mode) also removes every verb anchored at the slot, under the same lock.
    pub fn secret_mount_delete(
        &self,
        object_path: &str,
        principal: &Principal,
        pre: &crate::Preconditions,
        cascade: bool,
    ) -> std::result::Result<(), InvokeError> {
        refuse_over_cap(object_path)?;
        if !is_addressable_object_path(object_path) {
            return Err(InvokeError::Forbidden("object path is empty or uses the reserved '@' namespace".into()));
        }
        let backend = self
            .ctx
            .secrets_backend
            .clone()
            .ok_or_else(|| InvokeError::Trap("secrets mount is not configured on this host".into()))?;
        let mut empty_slot = false;
        let result = self.ctx.object_delete_then_hook(
            object_path,
            principal,
            CascadeMode::of_coupled(cascade).for_request(Some(pre)),
            None,
            &mut |attrs| {
                empty_slot = attrs.is_empty();
                if *pre != crate::Preconditions::default() {
                    check_mount_preconditions(object_path, pre, !attrs.is_empty())?;
                }
                Ok(())
            },
            &mut |_attrs| {
                backend.delete(object_path).map_err(|e| {
                    InvokeError::Unavailable(format!("secrets backend unreachable for '{object_path}': {e}"))
                })
            },
        );
        match &result {
            // Only verbs went from an empty slot, so no secret was deleted.
            Ok(()) if empty_slot => {}
            Ok(()) => crate::secrets::audit("delete", object_path, principal.label(), "ok"),
            Err(e) => crate::secrets::audit("delete", object_path, principal.label(), audit_outcome(e)),
        }
        result
    }
}

/// Max addressable direct children one `shape`/`shape-at` call examines. It bounds the per-call
/// `read_object` store I/O, which the epoch deadline does not interrupt mid host call.
const MAX_SHAPE_CHILDREN: usize = 10_000;

/// Hard per-call page cap for the VERB-TIER `object.query` binding (ADR-0071,
/// feature `verb-object-query`). Mirrors the HTTP plane's `GET /act` page bound
/// (`object_list::MAX_PAGE_SIZE`), so the two planes over the same primitive cannot
/// promise different envelopes. It is a CAP, not a suggestion: `ExecCtx::verb_query`
/// clamps to it and maps `limit = 0` onto it, so a guest can never ask the host to
/// materialize an unbounded result set inside a script heap (the js-runner's QuickJS
/// runtime bites at 24 MiB). Verbs should chunk well below it — a few hundred rows —
/// and thread the returned cursor.
pub(crate) const MAX_VERB_QUERY_LIMIT: usize = crate::object_list::MAX_PAGE_SIZE;

/// The shape of an object (ADR-0033): readable data-property names, readable
/// direct child object paths, and invokable verb names. Mapped to the WIT
/// `object-shape` record by the `object` capability's `shape`/`shape-at`.
pub(crate) struct ObjShape {
    pub properties: Vec<String>,
    pub children: Vec<String>,
    pub verbs: Vec<String>,
}

/// What the trusted-authors rule reads of a stored definition (ADR-0227).
fn record_author_facts(r: &crate::store::DeploymentRecord) -> crate::policy::AuthorFacts<'_> {
    let held = effective_grants(r);
    crate::policy::AuthorFacts {
        owner: &r.owner,
        code_writer: r.code_writer(),
        anonymous_code: r.anonymous_code(),
        compose: held.compose,
        data: held.object,
        event: held.event,
        llm: held.llm,
        runs_as_owner: r.runs_as_owner,
        native: false,
        verifies: r.http.as_ref().is_some_and(|h| h.verify.is_some()),
    }
}

/// The object read/write CORE, on `ExecCtx` so it is the single source of truth
/// shared by the data plane (via `WasmtimeExecutor`'s thin delegators above) and
/// the `object` capability (`HostState`, which holds only an `ExecCtx`). This is
/// where the per-property ACL / object-`$policy` / `final` / scope / size-cap
/// authorization actually lives — never duplicated.
/// ADR-0108 D7: `readers:<path>` resolves against the live store through the
/// object read gate, for exactly the principal being checked.
impl crate::policy::ReadersResolver for ExecCtx {
    fn principal_can_read(&self, path: &str, principal: &Principal) -> Decision {
        self.readers_can_read(path, principal)
    }
}

/// Called with each ancestor record a governance walk reads.
type AncestorVisitor<'a> = dyn FnMut(&str, &crate::store::Attrs) + 'a;

/// A governing anchor: its path and stored attributes.
type AnchorRecord = (String, std::rc::Rc<crate::store::Attrs>);

/// A folder above an object that hands reading, listing or both down to it (ADR-0226, ADR-0228): its `owner` and
/// `prop:` matchers resolve on the folder.
struct HandDown {
    path: String,
    owner: String,
    attrs: std::rc::Rc<crate::store::Attrs>,
    /// `None` where the folder leaves reading to the object's own default.
    read: Option<Vec<Subject>>,
    /// `None` where listing follows reading.
    list: Option<Vec<Subject>>,
}

impl HandDown {
    /// Whether the folder's own `list` names `p`, the object's owner left out.
    fn names(&self, list: &[Subject], p: &Principal) -> bool {
        held_list_admits(list, &self.owner, &self.attrs, p)
    }

    /// Whether the `read` list it hands down names `p`.
    fn reads(&self, p: &Principal) -> bool {
        self.read.as_deref().is_some_and(|read| self.names(read, p))
    }

    /// That list as atoms.
    fn read_atoms(&self) -> Vec<crate::policy::ReadAtom> {
        crate::policy::read_atoms(self.read.as_deref().unwrap_or_default(), &self.owner, Some(&self.attrs))
    }

    /// The list that takes in the readers from above the folder, if one does (ADR-0062).
    fn takes_in(&self) -> Option<&[Subject]> {
        [&self.read, &self.list].into_iter().flatten().map(Vec::as_slice).find(|l| l.contains(&Subject::Inherited))
    }

    /// Whether `list` admits `p` to an object below with no `$policy`, owned by `owner`: its own signed-in
    /// owner always, whatever the folder lists.
    fn admits(&self, list: &[Subject], owner: &str, p: &Principal) -> bool {
        p.subject.as_deref() == Some(owner) || self.names(list, p)
    }

    /// Whether `p` is shown such an object in a listing; `None` where that follows reading.
    fn lists(&self, owner: &str, p: &Principal) -> Option<bool> {
        self.list.as_deref().map(|list| self.admits(list, owner, p))
    }
}

/// A stored `$policy` as the gates ask it.
struct ParsedRule {
    policy: crate::policy::ObjectPolicy,
    /// `None` where listing follows reading.
    list: Option<Vec<Subject>>,
}

impl ParsedRule {
    fn of(record: &crate::store::ObjectPolicyRecord) -> Self {
        Self { policy: record.to_policy(), list: record.list_subjects() }
    }

    /// What a folder with this rule hands down to read and to list.
    fn handed(&self, inherit: crate::store::Inherit) -> (Option<Vec<Subject>>, Option<Vec<Subject>>) {
        let read = inherit.hands_read().then(|| self.policy.read.clone());
        let list = inherit.hands_list().then(|| self.list.as_ref().unwrap_or(&self.policy.read).clone());
        (read, list)
    }
}

/// Whether a row its caller may read is shown where names are listed: by the list that decides, else by the rule of
/// ADR-0028, which leaves an object with no readable member to its owner.
fn row_is_listed(listed: Option<bool>, members: usize, owner_is_caller: bool) -> bool {
    listed.unwrap_or(members > 0 || owner_is_caller)
}

/// Whether a caller may read an object and find it.
#[derive(Default)]
struct Admits {
    reads: bool,
    /// Never set without `reads`.
    lists: bool,
}

/// The refusal of a read by a caller who may list the object and not open it (ADR-0228 D5). It names nothing.
fn list_only_refusal() -> InvokeError {
    InvokeError::Forbidden("you may list this object and not read it".to_string())
}

/// Whether `p` reads an object with no `$policy`, owned by `owner`, that no anchor governs.
fn unanchored_read(owner: &str, handed: Option<&HandDown>, p: &Principal) -> bool {
    match handed.and_then(|h| h.read.as_ref().map(|read| (h, read))) {
        Some((handed, read)) => handed.admits(read, owner, p),
        None => crate::policy::ObjectPolicy::unwritten(owner).allows_read_ctx(p, owner, None),
    }
}

/// What a climb up an object's ancestors looks for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Seek {
    Anchor,
    /// Also the nearest ancestor that stores a `$policy`.
    Holder,
    /// Only that one: no marked anchor is above.
    NearestHolder,
}

/// How a climb up an object's ancestors ends.
enum Climbed {
    /// A marked anchor, which ends it.
    Anchor(AnchorRecord),
    /// No anchor: the nearest ancestor that stores a `$policy`, where the climb was asked for one.
    Nearest(Option<(String, Ancestor)>),
}

/// What stands above an object, for the rules that ask who its readers would be once a folder changed (ADR-0226).
pub(super) enum FolderAbove {
    /// A marked anchor, which decides whatever a nearer folder holds.
    Anchor,
    /// The nearest ancestor that stores a `$policy`, and what it hands down.
    Folder {
        path: String,
        record: std::rc::Rc<crate::store::Attrs>,
        hands: std::result::Result<Hands, AnchorWalkError>,
    },
    Nothing,
}

/// Which decisions a folder makes for the objects below it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Hands {
    pub(super) read: bool,
    pub(super) list: bool,
}

/// What the ancestors of an object that stores no `$policy` give it.
enum Above {
    /// A marked anchor, which decides everything (ADR-0062).
    Anchor(AnchorRecord),
    HandsDown(HandDown),
    Nothing,
}

/// What a delete writes at `@replay-floor/<path>` (ADR-0158 D4).
enum Tombstone {
    Nothing,
    /// A mark of the moment of the delete.
    Fresh,
    /// A mark already recorded, which withholds what it already did.
    Carried(serde_json::Value),
}

/// What the folder at `path`, the nearest ancestor that stores a `$policy`, hands down, if anything.
fn hand_down(path: String, found: Ancestor) -> std::result::Result<Option<HandDown>, AnchorWalkError> {
    const POLICY: &str = "an ancestor's stored $policy is malformed";
    let Some(record) = found.record else { return Ok(None) };
    // The governance judgement has parsed it only where folder rules are on.
    let (read, list) = match (found.inherit, found.policy) {
        (Some(inherit), _) if !inherit.hands_down() => return Ok(None),
        (Some(inherit), Some(rule)) => rule.handed(inherit),
        _ => {
            let stored = record.str_of("$policy").and_then(crate::store::parse_object_policy);
            let stored = stored.ok_or(AnchorWalkError::Malformed(POLICY))?;
            if !stored.inherit.hands_down() {
                return Ok(None);
            }
            ParsedRule::of(&stored).handed(stored.inherit)
        }
    };
    let owner = match record.get("$owner") {
        None => "anonymous".to_string(),
        Some(serde_json::Value::String(owner)) => owner.clone(),
        Some(_) => return Err(AnchorWalkError::Malformed("an ancestor's stored $owner is malformed")),
    };
    Ok(Some(HandDown { path, owner, attrs: record, read, list }))
}

/// Why the governing-anchor walk could not resolve: the store failed (the server's fault, 503), or a
/// stored record is malformed (data its owner controls, so it denies rather than faulting).
#[derive(Debug)]
pub(crate) enum AnchorWalkError {
    Store(String),
    Malformed(&'static str),
}

impl std::fmt::Display for AnchorWalkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(m) => f.write_str(m),
            Self::Malformed(m) => f.write_str(m),
        }
    }
}

/// Keys per page when a delete lists the shared state below its object.
const SHARED_KEY_PAGE: usize = 256;

impl ExecCtx {
    /// The `@shared` keys a delete of `object_path` clears (ADR-0030): those listed at the path and at the patterns
    /// anchored there, and those of the definitions `checked` names, which an index may miss; never a native's. The
    /// caller holds the one lock they share (ADR-0209). Empty where the mode leaves verbs.
    pub(crate) fn cleared_shared_keys(
        &self,
        mode: CascadeMode,
        object_path: &str,
        checked: &DeleteChecked,
    ) -> std::result::Result<Vec<String>, InvokeError> {
        // A path with a wildcard segment is a pattern's, whose definitions anchor elsewhere.
        if !mode.cascades() || crate::registry::has_wild_segment(object_path) {
            return Ok(Vec::new());
        }
        let lock = crate::registry::shared_lock_key(object_path);
        // The prefix below also lists a literal segment such as `{a}b`, which anchors elsewhere.
        let clears = |key: &str| {
            key.strip_prefix("@shared/").is_some_and(|def| {
                crate::registry::shared_lock_key(def) == lock && !self.registry.native_shares_at(def)
            })
        };
        let mut keys: BTreeSet<String> = checked
            .routes
            .iter()
            .map(|r| format!("@shared/{}", split_route(&crate::registry::canonical_route(r)).0))
            .chain([format!("@shared/{object_path}")])
            .filter(|k| clears(k))
            .collect();
        let prefix = format!("@shared/{object_path}/{{");
        let deadline = lazy_deadline();
        let fault = |e: std::io::Error| match e.kind() {
            std::io::ErrorKind::TimedOut => InvokeError::Timeout,
            _ => store_fault(object_path, "read", &e),
        };
        // A running isolation worker may have stored a key this process's cached index lacks.
        self.store.note_foreign_write();
        let mut q = crate::store::Query { prefix, limit: SHARED_KEY_PAGE, deadline, ..Default::default() };
        loop {
            if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                return Err(InvokeError::Timeout);
            }
            let (page, next) = self.store.page_keys(&q).map_err(fault)?;
            keys.extend(page.into_iter().map(|k| k.path).filter(|k| clears(k)));
            if next.is_none() {
                return Ok(keys.into_iter().collect());
            }
            q.cursor = next;
        }
    }

    /// Whether an object is stored strictly below `path`.
    fn any_object_below(&self, path: &str) -> std::io::Result<bool> {
        // With no owner every descendant is foreign, so the first one answers.
        Ok(!matches!(self.store.probe_foreign_descendant(path, None, 1)?, crate::store::Probe::None))
    }

    /// Whether any object is stored. Internal `@` keys are no objects, and the keys below `@` sort first.
    fn any_object_stored(&self) -> std::io::Result<bool> {
        let first_after = |cursor: Option<&str>| -> std::io::Result<Option<String>> {
            let (keys, _) = self.store.page_keys(&crate::store::Query {
                prefix: String::new(),
                order_by: None,
                descending: false,
                predicate: None,
                limit: 1,
                cursor: cursor.map(|c| crate::store::Cursor::new(c, c)),
                deadline: None,
            })?;
            Ok(keys.into_iter().next().map(|k| k.path))
        };
        match first_after(None)? {
            Some(k) if k.starts_with('@') => Ok(first_after(Some("@\u{10FFFF}"))?.is_some()),
            first => Ok(first.is_some()),
        }
    }

    /// Whether an object is stored that a rule declared by the verb at `route` may cover: strictly below the literal
    /// start of its path, at that start too when the path has no parameter, and any object when it has no start.
    pub(crate) fn rule_may_cover_stored(&self, route: &str) -> std::io::Result<bool> {
        let route = crate::registry::canonical_route(route);
        let Some(start) = crate::registry::concrete_ancestor(&route) else {
            return self.any_object_stored();
        };
        if !crate::registry::has_wild_segment(split_route(&route).0) && !self.store.get_attrs(&start)?.is_empty() {
            return Ok(true);
        }
        self.any_object_below(&start)
    }

    fn manages_all_left(&self, recs: &[crate::store::DeploymentRecord], principal: &Principal) -> bool {
        let readers_resolver = crate::discovery::RequestReaders::new(self);
        !recs.is_empty()
            && recs
                .iter()
                .all(|r| r.policy().allows(crate::policy::Action::Manage, principal, &readers_resolver).admits())
    }

    /// Whether the `DELETE` of the object the verb at `route` is bound to would remove that verb, the object being
    /// absent and the verb's closed declarations aside. A fault or a doubt is `false`.
    pub(crate) fn absent_delete_removes(&self, route: &str, principal: &Principal) -> bool {
        let route = crate::registry::canonical_route(route);
        let Some(object_path) = crate::registry::concrete_ancestor(&route) else { return false };
        if !is_addressable_object_path(&object_path) || refuse_over_cap(&object_path).is_err() {
            return false;
        }
        let absent = self.store.get_attrs(&object_path).is_ok_and(|a| a.is_empty());
        let Ok(recs) = self.anchored_definitions(&object_path) else { return false };
        absent
            && recs.iter().any(|r| r.route == route)
            && self.manages_all_left(&recs, principal)
            && kept_routes(&recs, CascadeMode::Cascade).is_empty()
    }

    /// The verbs among `recs` with a closed declaration, while an object is stored below the one being deleted. Only
    /// the data plane's cascade asks: `_cascade=refuse` lists every verb already, and a verb's delete removes none.
    /// A name that a verb staying after the delete keeps (`names_held`) does not count.
    fn closed_rule_routes(
        &self,
        object_path: &str,
        recs: &[crate::store::DeploymentRecord],
        mode: CascadeMode,
    ) -> std::result::Result<KeptRules, InvokeError> {
        let mut kept = KeptRules::default();
        let closed = |r: &crate::store::DeploymentRecord| r.data_properties.iter().any(|p| p.to_def().closed());
        if mode != CascadeMode::Cascade || !recs.iter().any(closed) {
            return Ok(kept);
        }
        let fault = |e: std::io::Error| store_fault(object_path, "read", &e);
        if !self.any_object_below(object_path).map_err(fault)? {
            return Ok(kept);
        }
        let gone: Vec<String> = recs.iter().map(|r| crate::registry::canonical_route(&r.route)).collect();
        let closed_defs = |r: &crate::store::DeploymentRecord| {
            let defs = r.data_properties.iter().map(crate::store::PropertyDefRecord::to_def);
            defs.filter(|d| d.closed()).collect::<Vec<_>>()
        };
        let going: Vec<_> = recs.iter().map(|r| (r.route.as_str(), closed_defs(r))).collect();
        for (rec, held) in recs.iter().zip(self.names_held(&going, &gone).map_err(fault)?) {
            if held.is_empty() {
                continue;
            }
            kept.routes.push(rec.route.clone());
            let refused = self
                .opening_refused(rec, &held)
                .map_err(|_| fault(std::io::Error::other("the declarations could not be judged")))?;
            kept.openable |= refused.as_ref().is_none_or(|o| o.names.len() < held.len());
            // The names the next opening write opens. Under an equal owner's rule the others are opened in the end; a
            // higher owner's leaves nothing to open.
            let stay = refused.as_ref().map_or(&[][..], |o| &o.names[..]);
            let mut opens: Vec<String> = held.iter().filter(|name| !stay.contains(name)).cloned().collect();
            if opens.is_empty() && refused.as_ref().is_some_and(|o| !o.higher) {
                opens = held;
            }
            if !opens.is_empty() {
                let words = super::manage::unaccepted_matchers(rec, &opens);
                kept.only_opening |= !words.is_empty() && self.may_take_only_opening(&rec.route);
                kept.unaccepted.extend(words.into_iter().map(|w| format!("{w} on '{}'", rec.route)));
            }
            if let Some(overlapped) = refused {
                kept.higher_owner = Some(kept.higher_owner == Some(true) || overlapped.higher);
                kept.remove_only |= overlapped.remove_only;
            }
        }
        Ok(kept)
    }

    /// A delete as both the data plane's `DELETE` and a verb's `delete-at` at the call run it: the addressability
    /// refusals, the locked body, then the `onDelete` hook once the lock is released. A delete that commits with its
    /// frame runs the same checks and removal there. See [`WasmtimeExecutor::object_delete`].
    pub(crate) fn object_delete_as(
        &self,
        object_path: &str,
        principal: &Principal,
        mode: CascadeMode,
        pre: Option<&crate::Preconditions>,
    ) -> std::result::Result<(), InvokeError> {
        refuse_unaddressable_delete(object_path)?;
        self.object_delete_then_hook(object_path, principal, mode, pre, &mut |_| Ok(()), &mut |_| Ok(()))
    }

    /// The locked delete body, then the `onDelete` hook once the lock is released. The hook fires whenever the store
    /// reported the object's row removed, also where a later step failed; that failure is still the result.
    fn object_delete_then_hook(
        &self,
        object_path: &str,
        principal: &Principal,
        mode: CascadeMode,
        pre: Option<&crate::Preconditions>,
        pre_check: &mut DeletePreStep<'_>,
        pre_step: &mut DeletePreStep<'_>,
    ) -> std::result::Result<(), InvokeError> {
        let mut removed = None;
        let result =
            self.object_delete_locked_tracked(object_path, principal, mode, pre, pre_check, pre_step, &mut removed);
        // The onDelete bus event was already recorded inside the lock (restact#983). The lock is
        // released BEFORE firing the onDelete hook (a hook that writes via `object.set` re-acquires
        // the lock; a non-reentrant std mutex). Then fire it under registrant authority
        // (ADR-0035/0039), best-effort.
        if let Some(read_set) = removed {
            mark_object(object_path, false);
            mark_blob(self, object_path, RowCharge::default(), None);
            let _key = crate::wasm_exec::LoadKeyScope::enter(crate::wasm_exec::load_key_of(principal));
            on_object_delete(self, object_path, principal.subject.as_deref(), read_set);
        }
        result
    }

    /// The decision a delete turns on, before anything else is read: the effective `delete` policy (a caller who
    /// may not read the object gets `not-found`), then ADR-0199's authority over a governing anchor. Shared by the
    /// locked body and by a verb's call-time check, so the two cannot disagree.
    fn delete_authority(
        &self,
        object_path: &str,
        attrs: &crate::store::Attrs,
        principal: &Principal,
    ) -> std::result::Result<DeleteAuthority, InvokeError> {
        // Object-level delete gate on the EFFECTIVE policy: own `$policy.delete`,
        // else a governing anchor's (ADR-0062 full governance — a workspace
        // owner's `delete=[owner]` reaches editor-created descendants), else the
        // owner-only default.
        // ADR-0100 D4: `restact.policy` — the
        // data-plane arm's object-level `$policy.delete` decision,
        // mirroring `object_read_allowed_checked`'s span (previously only a
        // denied READ minted one; a denied DELETE minted none).
        let policy_span = crate::telemetry::facade::policy_span();
        let _policy_entered = policy_span.enter();
        let mut effective = self.effective_object_policy(object_path, attrs);
        // The owner's authority needs no walk, so what cannot be told above does not take it away; the `onDelete`
        // read set it leaves is then the narrower one.
        if matches!(effective.source, PolicySource::Unresolvable) && self.owner_needs_no_walk(attrs, principal) {
            effective = self.write_policy(object_path, attrs, principal);
        }
        effective.require_resolved()?;
        let delete_allowed = effective.allows_delete(principal);
        let can_read = effective.allows_read(principal);
        let may_read = delete_allowed || can_read;
        if delete_allowed {
            crate::telemetry::facade::record_policy_allow(&policy_span);
        } else {
            crate::telemetry::facade::record_policy_deny(
                &policy_span,
                crate::telemetry::facade::PolicyDenyReason::Policy,
            );
        }
        drop(_policy_entered);
        if !delete_allowed {
            // A caller who may not READ the object gets the answer an absent
            // object gets; a reader who may not delete gets an honest 403.
            if !may_read {
                return Err(InvokeError::NotFound);
            }
            return Err(InvokeError::Forbidden(format!("may not delete object '{object_path}'")));
        }
        // ADR-0199: deleting a governing anchor changes the effective policy of what it governs,
        // as a `$policy` write does, so it needs that authority beside the `delete` list, whether
        // or not anything lies below (the answer must not say). Decided with the delete authority,
        // before any stored state is compared.
        if !self.anchor_delete_authority(object_path, attrs, principal)? {
            if !can_read {
                return Err(InvokeError::NotFound);
            }
            return Err(InvokeError::Forbidden(format!(
                "deleting governing anchor '{object_path}' requires the authority to write its '$policy'"
            )));
        }
        // The set an `onDelete` will carry, from the same policy value that decided this delete (ADR-0159). Built
        // for an authorized delete alone: it holds a copy of every name of a member list.
        let read_set = Arc::new(effective.pre_delete_read());
        Ok(DeleteAuthority { read_set, can_read })
    }

    /// Every stored definition anchored at `object_path`: read from the store, not this node's registry, so one
    /// another node deployed counts before this node has loaded it.
    fn anchored_definitions(
        &self,
        object_path: &str,
    ) -> std::result::Result<Vec<crate::store::DeploymentRecord>, InvokeError> {
        Ok(crate::registry::anchored_at(
            self.store.deployments_anchored_under(object_path).map_err(|e| store_fault(object_path, "read", &e))?,
            object_path,
        ))
    }

    /// A verb never removes a verb (ADR-0199 D6): decided after the delete and anchor authority, so only a caller
    /// who may delete here learns that one is anchored. The detail names no verb or route.
    fn refuse_anchored_definitions(recs: &[crate::store::DeploymentRecord]) -> std::result::Result<(), InvokeError> {
        if recs.is_empty() {
            return Ok(());
        }
        Err(InvokeError::Refused { code: "object-binding".into(), detail: OBJECT_BINDING_VERB_DELETE_DETAIL.into() })
    }

    /// A cascade removes verbs, so it asks of the object what a direct delete of each asks (ADR-0030): ownership, and
    /// write access to it. Decided from the row read under the object's lock.
    fn cascade_object_authority(
        &self,
        object_path: &str,
        attrs: &crate::store::Attrs,
        principal: &Principal,
        can_read: bool,
    ) -> std::result::Result<(), InvokeError> {
        let admitted = match stored_owner(attrs) {
            Some(owner) => crate::policy::owner_may_bind(&owner, principal, || {
                self.object_write_allowed_over(object_path, attrs, principal)
            })?,
            None => false,
        };
        if admitted {
            return Ok(());
        }
        if !can_read {
            return Err(InvokeError::NotFound);
        }
        Err(InvokeError::Forbidden(format!(
            "object '{object_path}' carries a verb, and removing it with the object needs ownership of the object and \
             write access to it"
        )))
    }

    /// Every definition the cascade removes must be one the caller may remove directly, which is `manage`
    /// (ADR-0060 D3). The refusal names a verb only when the caller's discovery would list it, and never one
    /// under a reserved name (ADR-0087).
    fn cascade_verb_authority(
        &self,
        object_path: &str,
        recs: &[crate::store::DeploymentRecord],
        principal: &Principal,
        can_read: bool,
    ) -> std::result::Result<(), InvokeError> {
        let readers_resolver = crate::discovery::RequestReaders::new(self);
        let mut unmanaged: Vec<&crate::store::DeploymentRecord> = recs
            .iter()
            .filter(|r| !r.policy().allows(crate::policy::Action::Manage, principal, &readers_resolver).admits())
            .collect();
        if unmanaged.is_empty() {
            return Ok(());
        }
        // A caller who may not read the object is answered as for an absent one.
        if !can_read {
            return Err(InvokeError::NotFound);
        }
        unmanaged.sort_by(|a, b| a.route.cmp(&b.route));
        let advertised = self.advertised.lock_safe().clone();
        let named = unmanaged.iter().find(|r| {
            !self.registry.is_reserved(crate::wasm_exec::split_route(&r.route).1)
                && crate::discovery::listed_to(
                    &r.requires,
                    &r.policy(),
                    advertised.as_deref(),
                    principal,
                    &readers_resolver,
                    self.trusted_authors.as_ref(),
                    &record_author_facts(r),
                )
        });
        let verb = match named {
            Some(r) => format!("a verb ('{}')", r.route),
            None => "a verb".to_string(),
        };
        Err(InvokeError::Forbidden(format!(
            "object '{object_path}' carries {verb} you may not manage, so you may not remove it; its owner must remove \
             it before the object can be deleted"
        )))
    }

    /// The refusals of a verb's delete of `object_path` that need no lock, in the locked body's order, against
    /// `attrs` as the frame saw them. The call surfaces them to the guest at once; the commit runs the locked body
    /// again against the stored state.
    pub(crate) fn delete_refusal_at_call(
        &self,
        object_path: &str,
        attrs: &crate::store::Attrs,
        principal: &Principal,
        mode: CascadeMode,
        departing: &std::collections::BTreeSet<String>,
        created: &std::collections::BTreeSet<String>,
    ) -> std::result::Result<(), InvokeError> {
        self.delete_authority(object_path, attrs, principal)?;
        if mode == CascadeMode::RefuseIfAnchored {
            Self::refuse_anchored_definitions(&self.anchored_definitions(object_path)?)?;
        }
        if let Some(guard) = self.delete_guard(object_path, attrs, departing)? {
            self.refuse_delete_over_stored(guard, object_path, principal, departing)?;
            self.refuse_delete_over_creates(guard, object_path, principal, created, departing)?;
        }
        Ok(())
    }

    /// [`Self::object_delete_locked_tracked`], returning the read set of a removed row, its hook not fired.
    #[cfg(test)]
    pub(crate) fn object_delete_locked(
        &self,
        object_path: &str,
        principal: &Principal,
        mode: CascadeMode,
        pre: Option<&crate::Preconditions>,
        pre_check: &mut DeletePreStep<'_>,
        pre_step: &mut DeletePreStep<'_>,
    ) -> std::result::Result<Option<Arc<crate::policy::PreDeleteRead>>, InvokeError> {
        let mut removed = None;
        self.object_delete_locked_tracked(object_path, principal, mode, pre, pre_check, pre_step, &mut removed)?;
        Ok(removed)
    }

    /// The locked body of [`WasmtimeExecutor::object_delete`], of the secrets mount's delete and of a `delete-at` at
    /// the call: existence, delete authority, (coupled mode) verb authority, preconditions, `pre_check`, the `onDelete` boundary
    /// (restact#983), `pre_step`, the store delete and the cascade all run
    /// under one `with_locks`. Every refusal a client can cause (authority, preconditions, `pre_check`) runs BEFORE
    /// the boundary is published, so a refused delete never emits an `onDelete`. `pre_check` is the caller's
    /// extra refusal (the secrets mount's precondition rules). `pre_step` runs once the boundary is
    /// recorded, before anything is removed; the secrets mount uses it to purge the backend inside the
    /// same critical section as the reference removal.
    ///
    /// `removed` gets the pre-delete read set (the one the `onDelete` event carries) once the store reports the
    /// object's row removed, whether or not a later step fails, for the caller to fire the `onDelete` hook AFTER the
    /// lock is released (the mutex is not reentrant). It stays `None` where the path held no object and only verbs left there were removed.
    #[allow(clippy::too_many_arguments)] // the shared body plus what it reports back
    fn object_delete_locked_tracked(
        &self,
        object_path: &str,
        principal: &Principal,
        mode: CascadeMode,
        pre: Option<&crate::Preconditions>,
        pre_check: &mut DeletePreStep<'_>,
        pre_step: &mut DeletePreStep<'_>,
        removed: &mut Option<Arc<crate::policy::PreDeleteRead>>,
    ) -> std::result::Result<(), InvokeError> {
        // The existence/policy gate + cascade + delete all run under the object's
        // write lock (ADR-0050: per-process today, a cross-node `pg_advisory_lock` on
        // the PostgreSQL backend), so the decision can't race a concurrent
        // write/delete (TOCTOU / SEC-6). `owner` admits nobody signed in where no `$owner` is stored;
        // the default `$policy.delete` is owner-only (today's behavior), and an owner
        // MAY open it (e.g. `delete:[role:admin]`). A denial does not name the owner
        // (SEC-4); not-found is distinct from forbidden so the HTTP layer maps 404 vs 403.
        // A shared-member write locks its anchor's one shared key, so the object and that key cover every value the
        // delete removes, in one call and from the path alone (ADR-0209: no lock is taken while holding one). The
        // definitions and the state are listed under the locks, after the caller's authority.
        // No `props` lock: a verb that stays keeps a going verb's rule only with a wider pattern (`takes_in`), so no
        // removal under that lock can count on the going verb to keep the staying one's rule. A second object
        // DELETE follows by the same order.
        let shared_lock = mode.shared_lock(object_path);
        let keys: Vec<&str> = std::iter::once(object_path).chain(shared_lock.as_deref()).collect();
        self.with_governed_locks(&keys, &mut |hold| {
            let checked =
                self.delete_checks_locked(object_path, principal, mode, pre, pre_check, &Default::default())?;
            if !self.admit_delete(hold, object_path, &checked, principal)? {
                return Ok(());
            }
            self.object_delete_checked(object_path, principal, mode, checked, pre_step, removed)
        })
    }

    /// The effects of a delete whose [`Self::delete_checks_locked`] passed under locks still held.
    pub(crate) fn object_delete_checked(
        &self,
        object_path: &str,
        principal: &Principal,
        mode: CascadeMode,
        checked: DeleteChecked,
        pre_step: &mut DeletePreStep<'_>,
        removed: &mut Option<Arc<crate::policy::PreDeleteRead>>,
    ) -> std::result::Result<(), InvokeError> {
        // Listed before anything is published or removed, so a failed listing changes nothing.
        let mut shared = self.cleared_shared_keys(mode, object_path, &checked)?;
        // With no object, only the verbs and the shared state go: nothing is published or purged for it.
        if !checked.holds_object() {
            if !shared.is_empty() {
                self.store.put_delete_batch(&[], &shared).map_err(|e| store_fault(object_path, "write", &e))?;
            }
            return self.delete_cascade_locked(mode, &checked);
        }
        self.delete_prepare_locked(object_path, principal, &checked, pre_step)?;
        // ADR-0100 D4: `restact.store.op` (`op="delete"`) around the
        // actual store delete (which fires in every mode).
        let op_span = crate::telemetry::facade::store_op_span(self.store.backend_tag(), "delete");
        let _op_entered = op_span.enter();
        let op_start = std::time::Instant::now();
        // The row and the shared state go in one step, so a failure keeps both and no reader sees a value without
        // its object.
        let result = if shared.is_empty() {
            self.store.delete_attrs(object_path)
        } else {
            shared.push(object_path.to_string());
            self.store.put_delete_batch(&[], &shared)
        }
        .map_err(|e| store_fault(object_path, "write", &e));
        crate::telemetry::facade::record_store_op_duration(
            self.store.backend_tag(),
            "delete",
            result.is_ok(),
            op_start.elapsed().as_secs_f64(),
        );
        result?;
        // The `onDelete` hook's registrant check decides on the pre-delete read set (ADR-0159 D4).
        *removed = Some(checked.read_set.clone());
        // The row goes before its verbs, so no verb is removed when the store refuses to remove the row.
        self.delete_cascade_locked(mode, &checked)
    }

    /// The refusals of the locked delete body, in its order, against the row stored now: existence, delete
    /// authority, (cascading modes) the anchored verbs, preconditions, `pre_check`, the verbs the cascade may not
    /// remove (ADR-0217, ADR-0219) and the governing anchor. It writes nothing and publishes nothing, so a refusal
    /// leaves the store as it was. The caller holds the object's lock; an atomic commit runs this for every delete
    /// before it writes any, with `departing` the other paths it deletes. A path with no object is judged by
    /// [`Self::absent_delete_checks`].
    pub(crate) fn delete_checks_locked(
        &self,
        object_path: &str,
        principal: &Principal,
        mode: CascadeMode,
        pre: Option<&crate::Preconditions>,
        pre_check: &mut DeletePreStep<'_>,
        departing: &std::collections::BTreeSet<String>,
    ) -> std::result::Result<DeleteChecked, InvokeError> {
        // restact#205: a store error is a fault (503), never an empty "absent".
        let attrs = self
            .store
            .get_attrs(object_path)
            .map_err(|_| InvokeError::Unavailable("the object store could not be read".to_string()))?;
        if attrs.is_empty() {
            return self.absent_delete_checks(object_path, principal, mode, pre, pre_check);
        }
        let DeleteAuthority { read_set, can_read } = self.delete_authority(object_path, &attrs, principal)?;
        let mut recs = Vec::new();
        let mut routes: Vec<String> = Vec::new();
        let mut span = None;
        if mode.cascades() {
            // The definitions come from the STORE (not this node's registry), so one
            // another node deployed is removed, and its authority checked, before this
            // node has loaded it.
            recs = self.anchored_definitions(object_path)?;
            routes = recs.iter().map(|r| r.route.clone()).collect();
            if mode == CascadeMode::RefuseIfAnchored {
                Self::refuse_anchored_definitions(&recs)?;
            }
            // ADR-0100 D4: `restact.object.delete` is recorded ONLY when the deleted object actually binds a
            // verb here (a coupled-mode cascade), so a plain object's delete creates no such span.
            span = (!routes.is_empty()).then(crate::telemetry::facade::object_delete_span);
            // RefuseIfAnchored has returned above unless nothing is anchored, so these bind the data plane's cascade.
            let _entered = span.as_ref().map(|s| s.enter());
            if !recs.is_empty() {
                self.cascade_object_authority(object_path, &attrs, principal, can_read)?;
                self.cascade_verb_authority(object_path, &recs, principal, can_read)?;
            }
        }
        // Conditional DELETE (ADR-0061, RFC 9110 13.2.1): the data-plane `If-Match` / `If-None-Match` run inside
        // the lock, after the existence, delete-authority and (coupled mode) bound-verb authority gates, so a
        // caller who may not delete gets `403` and an absent object `404`, never `400` or `412`.
        if let Some(pre) = pre {
            self.check_http_preconditions(object_path, principal, &attrs, pre)?;
        }
        pre_check(&attrs)?;
        let kept = kept_routes(&recs, mode);
        let closed = self.closed_rule_routes(object_path, &recs, mode)?;
        if !kept.is_empty() || !closed.routes.is_empty() {
            return Err(blocked_cascade_refusal(object_path, principal, mode, true, kept, closed));
        }
        // ADR-0199, ADR-0226 D5: the last refusal, so only a caller every other check admits learns of it.
        let guard = self.delete_guard(object_path, &attrs, departing)?;
        if let Some(guard) = guard {
            self.refuse_delete_over_stored(guard, object_path, principal, departing)?;
        }
        Ok(DeleteChecked { attrs, read_set, routes, span, guard })
    }

    /// The checks of a delete at a path that holds no object (ADR-0030): a coupled mode's DELETE removes the verbs
    /// still anchored there when the caller may `manage` every one (ADR-0217 D7), and is otherwise answered
    /// `not-found`, ahead of every other refusal.
    fn absent_delete_checks(
        &self,
        object_path: &str,
        principal: &Principal,
        mode: CascadeMode,
        pre: Option<&crate::Preconditions>,
        pre_check: &mut DeletePreStep<'_>,
    ) -> std::result::Result<DeleteChecked, InvokeError> {
        // A verb's own delete never removes a verb, so it finds no object here.
        if !matches!(mode, CascadeMode::Cascade | CascadeMode::RefuseAfterAuthority) {
            return Err(InvokeError::NotFound);
        }
        let recs = self.anchored_definitions(object_path)?;
        if !self.manages_all_left(&recs, principal) {
            return Err(InvokeError::NotFound);
        }
        let attrs = crate::store::Attrs::new();
        if let Some(pre) = pre {
            if let Some(e) = pre.refusal() {
                return Err(e);
            }
            // `If-Match` never holds with no object.
            if pre.if_match.is_some() {
                return Err(InvokeError::NotFound);
            }
        }
        pre_check(&attrs)?;
        let kept = kept_routes(&recs, mode);
        let closed = self.closed_rule_routes(object_path, &recs, mode)?;
        if !kept.is_empty() || !closed.routes.is_empty() {
            return Err(blocked_cascade_refusal(object_path, principal, mode, false, kept, closed));
        }
        Ok(DeleteChecked {
            attrs,
            read_set: Arc::new(crate::policy::PreDeleteRead::deny_all()),
            routes: recs.into_iter().map(|r| r.route).collect(),
            span: Some(crate::telemetry::facade::object_delete_span()),
            guard: None,
        })
    }

    /// The first effects of a delete the checks admitted: the `onDelete` boundary (restact#983), the tombstone
    /// (ADR-0158 D4) and the caller's `pre_step`, all before anything is removed. A fault here
    /// refuses a delete that has removed nothing; a boundary or tombstone left by a later failure only withholds
    /// more history.
    pub(crate) fn delete_prepare_locked(
        &self,
        object_path: &str,
        principal: &Principal,
        checked: &DeleteChecked,
        pre_step: &mut DeletePreStep<'_>,
    ) -> std::result::Result<(), InvokeError> {
        let _entered = checked.span.as_ref().map(|s| s.enter());
        publish_delete_boundary(self, object_path, principal.subject.as_deref(), checked.read_set.clone())?;
        self.write_tombstone(object_path, &checked.attrs)?;
        pre_step(&checked.attrs)
    }

    /// The cascade of a delete that removes the verbs anchored at the object, after the object's row and their shared
    /// state are gone. For each verb the store write happens FIRST and its error
    /// propagates (503 `unavailable`, as the deploy-management plane's own handling): the registry entry and the
    /// peer notify are only touched after the store accepts, so a refused removal never desyncs the in-memory cache
    /// from disk.
    fn delete_cascade_locked(
        &self,
        mode: CascadeMode,
        checked: &DeleteChecked,
    ) -> std::result::Result<(), InvokeError> {
        if !mode.cascades() {
            return Ok(());
        }
        let _entered = checked.span.as_ref().map(|s| s.enter());
        for route in &checked.routes {
            let (op, v) = split_route(route);
            let store_route = crate::registry::canonical_route(route);
            self.store.delete_deployment(&store_route).map_err(|e| {
                // `route` is the DEPLOYER's own chosen route, quoted with `{route:?}` (Debug).
                tracing::error!(
                    target: crate::telemetry::facade::TARGET_GUEST_WASM,
                    "object-delete cascade: store refused to remove verb {route:?}: {e}"
                );
                InvokeError::Refused {
                    code: "unavailable".into(),
                    detail: "the durable store refused the write (see server log)".into(),
                }
            })?;
            let (_, gone) = self.registry.remove_exact_gone(op, v);
            self.drop_unreferenced(gone);
            // Cascade the removal to peer nodes too (ADR-0050); no-op single-node.
            self.coordinator.notify_registry_change(&store_route);
        }
        Ok(())
    }

    /// The page-token key (ADR-0071 A4), read by tests that open an issued token.
    #[cfg(test)]
    pub(crate) fn page_token_key(&self) -> &PageTokenKey {
        &self.page_token_key
    }

    /// Ordered, prefix-scoped, ACL-filtered object query — the security layer over
    /// [`Store::page_keys`](crate::store::Store::page_keys) and
    /// [`Store::load_rows`](crate::store::Store::load_rows). Rows are examined in order, the unaddressable and
    /// unreadable ones are dropped, the optional equality predicate applies to READABLE attrs (a denied
    /// property never matches — no info leak), and loads go on until the page fills or the store is exhausted.
    /// Returns each object's FULL readable map + the next cursor (`None` when exhausted). Backs the native
    /// `query` capability (ADR-0052); `GET /act` is [`list_page`](Self::list_page).
    ///
    /// The continuation is a SEALED token (ADR-0071 A1): `token` in, token out, bound
    /// to `plane`, the query and the caller; a token not issued for exactly this is
    /// `Err(Refused)` before any store read.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn query_objects(
        &self,
        plane: TokenPlane,
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: usize,
        token: Option<&str>,
        principal: &Principal,
    ) -> Result<(Vec<crate::store::QueryObject>, Option<String>), PageTokenError> {
        // `MAX_QUERY_SCAN` >> any sane page, so a well-permissioned query is unaffected. It is a
        // PARAMETER on the inner method below so a test can drive the short-page-with-cursor path
        // without seeding 10k objects.
        self.query_objects_capped(
            plane,
            prefix,
            order_by,
            descending,
            predicate,
            limit,
            token,
            principal,
            MAX_QUERY_SCAN,
        )
    }

    /// The VERB-TIER entry point to [`query_objects`](Self::query_objects) — the
    /// `object.query` capability method (ADR-0071, feature `verb-object-query`).
    ///
    /// Identical semantics and identical ACL gate; the only difference is that the
    /// page size is CLAMPED to [`MAX_VERB_QUERY_LIMIT`] and `limit = 0` means the cap
    /// rather than the store's "unbounded". That clamp is the load-bearing design rule
    /// of ADR-0071: a guest runtime (the QuickJS js-runner caps its heap at 24 MiB)
    /// must never be able to ask for a result set that does not fit in it, so the
    /// binding is chunk-capable by CONSTRUCTION, not by convention. Over-large limits
    /// clamp silently and return a continuation cursor rather than failing — pagination
    /// still progresses, and a verb that ignores the cursor simply sees a short page
    /// (the documented "drive pagination off the cursor, never off a short page" rule,
    /// which the candidate-scan cap already imposed).
    ///
    /// `page_bytes` ends a page by size too: [`verb_page_bytes`] of the memory the page has to fit in.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn verb_query(
        &self,
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: u32,
        token: Option<&str>,
        principal: &Principal,
        deadline: Option<std::time::Instant>,
        page_bytes: usize,
    ) -> Result<(Vec<crate::store::QueryObject>, Option<String>), PageTokenError> {
        self.verb_page(prefix, order_by, descending, predicate, limit, token, principal, deadline, page_bytes, None)
    }

    /// `verb_query` whose rows carry only the members `select` names (feature
    /// `verb-object-query-select`, ADR-0071).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn verb_query_select(
        &self,
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: u32,
        token: Option<&str>,
        principal: &Principal,
        deadline: Option<std::time::Instant>,
        page_bytes: usize,
        select: &BTreeSet<String>,
    ) -> Result<(Vec<crate::store::QueryObject>, Option<String>), PageTokenError> {
        let select = Some(select);
        self.verb_page(prefix, order_by, descending, predicate, limit, token, principal, deadline, page_bytes, select)
    }

    #[allow(clippy::too_many_arguments)]
    fn verb_page(
        &self,
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: u32,
        token: Option<&str>,
        principal: &Principal,
        deadline: Option<std::time::Instant>,
        page_bytes: usize,
        select: Option<&BTreeSet<String>>,
    ) -> Result<(Vec<crate::store::QueryObject>, Option<String>), PageTokenError> {
        let limit = if limit == 0 { MAX_VERB_QUERY_LIMIT } else { (limit as usize).min(MAX_VERB_QUERY_LIMIT) };
        self.query_objects_bounded(
            TokenPlane::Query,
            prefix,
            order_by,
            descending,
            predicate,
            limit,
            token,
            principal,
            MAX_QUERY_SCAN,
            &ReadLimits { page: page_bytes, window: page_bytes, ..ReadLimits::default() },
            MAX_QUERY_ANCESTOR_READS,
            deadline,
            select,
        )
    }

    /// [`query_objects`](Self::query_objects) with an explicit candidate-scan cap: ACL
    /// filtering happens AFTER the store's LIMIT, so a low-privilege caller in a large
    /// store could otherwise drive an unbounded scan (O(all objects), O(N²/batch) file I/O
    /// on FsStore) to fill one page. Cap candidate rows EXAMINED; on the cap, return a
    /// SHORT page plus a continuation cursor at the last examined row so pagination still
    /// progresses (the caller resumes the scan rather than re-running it).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn query_objects_capped(
        &self,
        plane: TokenPlane,
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: usize,
        token: Option<&str>,
        principal: &Principal,
        max_scan: usize,
    ) -> Result<(Vec<crate::store::QueryObject>, Option<String>), PageTokenError> {
        self.query_objects_bounded(
            plane,
            prefix,
            order_by,
            descending,
            predicate,
            limit,
            token,
            principal,
            max_scan,
            &ReadLimits::default(),
            MAX_QUERY_ANCESTOR_READS,
            None,
            None,
        )
    }

    /// [`query_objects_capped`](Self::query_objects_capped) with an explicit ancestor-read bound and a wall
    /// `deadline`.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn query_objects_until(
        &self,
        plane: TokenPlane,
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: usize,
        token: Option<&str>,
        principal: &Principal,
        max_scan: usize,
        max_ancestor_reads: usize,
        deadline: Option<std::time::Instant>,
    ) -> Result<(Vec<crate::store::QueryObject>, Option<String>), PageTokenError> {
        self.query_objects_bounded(
            plane,
            prefix,
            order_by,
            descending,
            predicate,
            limit,
            token,
            principal,
            max_scan,
            &ReadLimits::default(),
            max_ancestor_reads,
            deadline,
            None,
        )
    }

    /// A verb query of `select`'s members, with the other limits of [`query_objects`](Self::query_objects).
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn query_selected(
        &self,
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: usize,
        token: Option<&str>,
        principal: &Principal,
        select: Option<&BTreeSet<String>>,
    ) -> Result<(Vec<crate::store::QueryObject>, Option<String>), PageTokenError> {
        self.query_objects_bounded(
            TokenPlane::Query,
            prefix,
            order_by,
            descending,
            predicate,
            limit,
            token,
            principal,
            MAX_QUERY_SCAN,
            &ReadLimits::default(),
            MAX_QUERY_ANCESTOR_READS,
            None,
            select,
        )
    }

    /// [`query_objects_capped`](Self::query_objects_capped) with an explicit bound on the ancestor store
    /// reads one call may spend (a parameter so a test needs no 20k reads). Past it the page ends like the
    /// scan cap does: short, with a cursor at the last examined row.
    ///
    /// `deadline` is the calling frame's wall limit: a host call is not interrupted by the epoch, so it is
    /// checked before every store batch and every row, and past it the call fails with
    /// [`PageTokenError::DeadlinePassed`], never a short page. The store checks it too (Mem and Fs before each
    /// row read, PostgreSQL between load statements), so the overrun is one store read, on PostgreSQL one
    /// statement, plus one row's memoised ancestor walk (path depth).
    #[allow(clippy::too_many_arguments)]
    fn query_objects_bounded(
        &self,
        plane: TokenPlane,
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: usize,
        token: Option<&str>,
        principal: &Principal,
        max_scan: usize,
        limits: &ReadLimits,
        max_ancestor_reads: usize,
        deadline: Option<std::time::Instant>,
        select: Option<&BTreeSet<String>>,
    ) -> Result<(Vec<crate::store::QueryObject>, Option<String>), PageTokenError> {
        let project = match select {
            None => Projection::All,
            Some(returned) => Projection::Only { returned, filter: predicate.map(|(key, _)| key), order: order_by },
        };
        let (rows, next) = self.registry.judged(|| {
            self.query_page(
                plane,
                prefix,
                order_by,
                descending,
                predicate,
                limit,
                token,
                principal,
                max_scan,
                limits,
                max_ancestor_reads,
                deadline,
                project,
                None,
            )
        })??;
        Ok((rows.into_iter().map(|r| r.object).collect(), next))
    }

    /// A listing in path order (`GET /act` and the facet's `list_objects`): each row's member count and the
    /// values `mask` names, so a page weighs only what it answers with. `filter` is an equality on a readable
    /// member. Past `deadline` the scan fails with [`PageTokenError::DeadlinePassed`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn list_page(
        &self,
        prefix: &str,
        filter: Option<(&str, &str)>,
        mask: &std::collections::BTreeSet<String>,
        limit: usize,
        token: Option<&str>,
        principal: &Principal,
        deadline: Option<std::time::Instant>,
    ) -> Result<(Vec<crate::store::ListedObject>, Option<String>), PageTokenError> {
        // A page that neither filters on nor returns a value shows nothing the site's checks judge (ADR-0221).
        let checks = self
            .site_checks
            .as_deref()
            .filter(|_| filter.is_some() || !mask.is_empty())
            .map(|registry| PageChecks::new(registry, principal, deadline));
        let (rows, next) = self.registry.judged(|| {
            self.query_page(
                TokenPlane::Listing,
                prefix,
                None,
                false,
                filter,
                limit,
                token,
                principal,
                MAX_QUERY_SCAN,
                &ReadLimits::default(),
                MAX_QUERY_ANCESTOR_READS,
                deadline,
                Projection::Only { returned: mask, filter: filter.map(|(key, _)| key), order: None },
                checks,
            )
        })??;
        let listed = rows
            .into_iter()
            .map(|r| crate::store::ListedObject { path: r.object.path, members: r.members, values: r.object.readable })
            .collect();
        Ok((listed, next))
    }

    /// The page loop. `project` is what each row keeps of its members; only the listing has the site's `checks`
    /// judge a row.
    #[allow(clippy::too_many_arguments)]
    fn query_page(
        &self,
        plane: TokenPlane,
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: usize,
        token: Option<&str>,
        principal: &Principal,
        max_scan: usize,
        limits: &ReadLimits,
        max_ancestor_reads: usize,
        deadline: Option<std::time::Instant>,
        project: Projection<'_>,
        mut checks: Option<PageChecks<'_>>,
    ) -> Result<(Vec<PageRow>, Option<String>), PageTokenError> {
        // Every caller's prefix follows the listing grammar, checked before any store read so a refusal is no
        // timing probe of what lives under a path the caller cannot name (ADR-0028 L2, ADR-0071). It runs for both
        // planes: `GET /act`, a verb's `query` and a custom route's `RouteExecutor::query_objects` all land here.
        if let Some(why) = crate::object_list::prefix_refusal(prefix) {
            return Err(PageTokenError::PrefixRefused(why));
        }
        // One memo for the whole scan: rows under a shared prefix share an ancestor read while it is still
        // fresh for the record they judge (see `AncestorMemo`).
        let _memo = AncestorMemoScope::open();
        let reads_at_start = ancestor_memo_misses();
        // The log lines name the plane, never the (caller- or guest-chosen) prefix.
        let plane_label = match plane {
            TokenPlane::Listing => "listing",
            TokenPlane::Query => "query",
        };
        // Collect up to `limit + 1` READABLE objects: the extra one tells us whether a
        // further page exists, so a continuation cursor is emitted ONLY when a further
        // readable object really remains (matching `GET /act`'s no-silent-token rule).
        // restact#261: ordering must not leak what the caller cannot read. A reserved
        // `$`-key (`$policy`, `$owner`, `$provenance`, …) is never an ordering column
        // (refused as an empty page, like any read-denied result). A declared member
        // is ordered as ABSENT unless EVERY declaration of it is instance-scoped and has a
        // read ACL that STATICALLY admits this caller (`shared` state is never part of an
        // instance representation; a hidden, or row-dependent `owner`/`prop:` ACL needs the
        // row). Otherwise each row is placed by what this caller may read on it (`query_placed`),
        // on every store: a row the filter hid the column from orders as absent, with order-value `text("")`.
        if order_by.is_some_and(is_reserved_property) {
            return Ok((Vec::new(), None));
        }
        // One registry read feeds both decisions, so a redeploy cannot split them.
        // Only declarations that can cover a row under the prefix decide the ordering: another subtree's
        // declaration must not move this query onto the scan that examines the whole prefix.
        let decls = order_by.map(|col| self.registry.declarations_named_under(col, prefix)).unwrap_or_default();
        // ADR-0087 D4: while a mount is configured, `value` never orders a page (a slot's
        // pre-mount value would rank its row).
        let mount_value = order_by == Some("value") && self.secrets_mount_pattern.is_some();
        // A row is judged by the declarations that cover its own path, so a denying declaration elsewhere
        // hides nothing from an uncovered row: `text("")` is reported per row, where the filter hid the column.
        if let Some(col) = order_by {
            let admitted = !mount_value && decls.iter().all(|d| d.statically_admits_member_read(principal));
            if !admitted {
                let identity = QueryIdentity {
                    prefix,
                    order_by: Some(col),
                    descending,
                    predicate,
                    subject: principal.subject.as_deref(),
                    placed: Some(crate::page_token::caller_digest(principal)),
                };
                return self.query_placed(
                    plane,
                    &identity,
                    col,
                    limit,
                    token,
                    principal,
                    max_scan,
                    limits,
                    max_ancestor_reads,
                    deadline,
                    reads_at_start,
                    project,
                );
            }
        }
        let hidden_col = order_by.filter(|_| {
            !mount_value && !decls.is_empty() && decls.iter().all(|d| d.statically_denies_member_read(principal))
        });
        let order_by =
            order_by.filter(|_| !mount_value && decls.iter().all(|d| d.statically_admits_member_read(principal)));
        // ADR-0071 A3/A5: the token is bound to the EFFECTIVE ordering and this caller. A token
        // not issued for exactly this query is refused before any store read.
        let identity = QueryIdentity {
            prefix,
            order_by,
            descending,
            predicate,
            subject: principal.subject.as_deref(),
            placed: None,
        };
        let mut cur = match token {
            Some(t) => self.resume_point(plane, plane_label, &identity, t, deadline)?,
            None => None,
        };
        // Rows examined between two fresh starts of the counted ancestor reads; 0 never starts afresh.
        let batch = if limit == 0 { 0 } else { limit.saturating_add(1).saturating_mul(2).max(64) };
        // A store whose ordered scan reads the whole prefix per call spends the same reads on any batch, so
        // one call asks for every key the scan cap can still use (+1 to see the cap row) instead of
        // repeating that scan per batch (ADR-0077).
        let one_ordered_batch = limit > 0 && order_by.is_some() && self.store.ordered_query_scans_prefix();
        let load_bytes = if order_by.is_some() { limits.ordered_batch } else { limits.path_batch };
        // One load asks for up to a batch of rows, and about twice what was used after it stopped early.
        let most = if batch == 0 { usize::MAX } else { batch };
        let mut ask = most;
        let mut names = BTreeSet::new();
        let want = project.want(&mut names, principal.subject.as_deref());
        ancestor_memo_clear();
        ancestor_memo_bound(limits.memo);
        let mut out: Vec<PageRow> = Vec::new();
        let mut page_bytes = HeldBytes::default();
        let mut scanned = 0usize;
        // The last key examined: the resume point of a capped page.
        let mut last_seen: Option<crate::store::PageKey> = None;
        let pred = predicate.map(|(k, v)| crate::store::PredMatcher::new(k, v));
        let mut capped = false;
        // A further readable row exists and the page takes no more.
        let mut more = false;
        // Fixed text only, never a prefix: which bound ended the page.
        let mut reason = "scan";
        'fetch: loop {
            wall_check(deadline).map_err(|_| PageTokenError::DeadlinePassed)?;
            let q = crate::store::Query {
                prefix: prefix.to_string(),
                order_by: order_by.map(str::to_string),
                descending,
                predicate: None, // applied below on READABLE attrs (ACL-safe)
                limit: if one_ordered_batch { max_scan.saturating_sub(scanned).saturating_add(1) } else { batch },
                cursor: cur.take(),
                deadline,
            };
            let (keys, next) = self.listing_call(plane_label, deadline, || self.store.page_keys(&q))?;
            let mut rest = keys.as_slice();
            while !rest.is_empty() {
                // Made before the load whose rows it judges.
                let loaded_at = Turn::new(&self.registry);
                let (examined, after, rows, _held) =
                    self.load_keys(plane_label, rest, &mut ask, most, want, checks.as_ref(), load_bytes, deadline)?;
                rest = after;
                let mut rows = rows.into_iter().peekable();
                for key in examined {
                    wall_check(deadline).map_err(|_| PageTokenError::DeadlinePassed)?;
                    if batch > 0 && scanned > 0 && scanned.is_multiple_of(batch) {
                        ancestor_memo_new_window();
                    }
                    // restact#458: every key the store hands back spends the scan cap and
                    // advances the resume point, addressable or not (a prefix scan over
                    // host-reserved rows must not walk them for free).
                    if scanned >= max_scan {
                        capped = true;
                        reason = "scan";
                        break 'fetch;
                    }
                    if scanned > 0 && ancestor_memo_misses().saturating_sub(reads_at_start) >= max_ancestor_reads {
                        capped = true;
                        reason = "ancestor_reads";
                        break 'fetch;
                    }
                    scanned += 1;
                    let before = last_seen.replace(key.clone());
                    let Some(row) = rows.next_if(|r| r.path == key.path) else { continue };
                    if !is_addressable_object_path(&row.path) {
                        continue;
                    }
                    let route = checks.as_ref().map(|_| format!("{}:get", row.path));
                    let judge = checks.as_ref().zip(route.as_deref()).and_then(|(c, route)| c.row(route));
                    let again = || {
                        scanned += 1;
                        let (one, checks) = (std::slice::from_ref(key), checks.as_ref());
                        let loaded =
                            self.load_keys(plane_label, one, &mut 1, most, want, checks, load_bytes, deadline)?;
                        Ok(loaded.2.into_iter().next())
                    };
                    let judged = settle_row(&loaded_at, row, again, |mut row, turn| {
                        // The order value places the row, so a page cannot do without it.
                        let has_col = match order_by {
                            Some(col) => Stored::of(Cow::Borrowed(&*row.attrs), &row.left_out, want)
                                .value(col)
                                .map_err(|_| left_out_fault(plane_label))?
                                .is_some(),
                            None => false,
                        };
                        // A record that moved in the order since its key was read is a later page's, or none's.
                        if order_by.is_some() && crate::store::PageKey::of(order_by, &row.path, &row.attrs) != *key {
                            return Ok(None);
                        }
                        let owner_is_caller = row.attrs.str_of("$owner") == Some(principal.label());
                        // A judged row is read whole, within the bound of a plain read. One past it is never shown.
                        let whole = judge.as_ref().map(|_| {
                            let stored = Stored::of(Cow::Borrowed(&*row.attrs), &row.left_out, crate::store::Want::All);
                            let (keep, turn) = (Keep::Bounded, Some(turn));
                            self.read_members(&row.path, stored, principal, keep, Projection::All, turn)
                        });
                        let oversized = matches!(whole, Some(Err(Unread::Failed(InvokeError::Refused { .. }))));
                        let read = match whole {
                            Some(read) if !oversized => read,
                            _ => {
                                let stored = Stored::of(row.attrs.take_or_borrow(), &row.left_out, want);
                                let (keep, turn) = (Keep::Unbounded, Some(turn));
                                self.read_members(&row.path, stored, principal, keep, project, turn)
                            }
                        };
                        Ok(Some((row.path, has_col, owner_is_caller, oversized, read)))
                    })?;
                    let Some((path, has_col, owner_is_caller, oversized, read)) = judged else { continue };
                    // A row whose walk faulted is omitted (the fault is logged); the page is a
                    // best-effort listing, unlike a single-object read.
                    let (mut readable, holders, members, listed) = match read {
                        Ok(Members::Readable { attrs, holders, count, listed, .. }) => (attrs, holders, count, listed),
                        // Its path is all this caller is shown, and only by a listing: nothing it holds is judged,
                        // so no filter matches it.
                        Ok(Members::Denied { listed: true, .. })
                            if matches!(plane, TokenPlane::Listing) && pred.is_none() =>
                        {
                            if limit > 0 && out.len() == limit {
                                more = true;
                                break 'fetch;
                            }
                            let mut object = crate::store::QueryObject {
                                order_value: path.clone(),
                                path,
                                readable: crate::store::Attrs::new(),
                                order_rank: 1,
                            };
                            let weight = weigh_row(&mut object, order_by, project);
                            if !out.is_empty() && page_bytes.bytes().saturating_add(weight) > limits.page {
                                more = true;
                                reason = "bytes";
                                break 'fetch;
                            }
                            page_bytes.add(weight);
                            out.push(PageRow { object, members: None, weight });
                            continue;
                        }
                        Err(Unread::LeftOut) => return Err(left_out_fault(plane_label)),
                        _ => continue,
                    };
                    if !row_is_listed(listed, members, owner_is_caller) {
                        continue;
                    }
                    // The page ends before a row it has no hook time for. Only a judged row starts that time, so
                    // every page gets past one, and a row the caller may not read brings no token.
                    if judge.is_some() && checks.as_ref().is_some_and(PageChecks::spent) {
                        (capped, reason, scanned, last_seen) = (true, "hook_time", scanned - 1, before);
                        break 'fetch;
                    }
                    if pred.as_ref().is_some_and(|p| !p.matches(&readable)) {
                        continue;
                    }
                    if let Some((judge, checks)) = judge.as_ref().zip(checks.as_mut()) {
                        // With a mask alone a full page needs no verdict. With a filter a refused row must
                        // cause no token, so the one past the page is judged too.
                        let full = limit > 0 && out.len() == limit;
                        if full && pred.is_none() {
                            more = true;
                            break 'fetch;
                        }
                        let shown = match checks.judge_row(judge, (!oversized).then_some(&readable), full) {
                            RowVerdict::Show => true,
                            RowVerdict::Withhold if pred.is_some() => continue,
                            RowVerdict::Withhold => false,
                            RowVerdict::EndPage => {
                                (capped, reason, scanned, last_seen) = (true, "hook_time", scanned - 1, before);
                                break 'fetch;
                            }
                        };
                        readable.retain(|name, _| shown && project.lists(name));
                    }
                    // ADR-0083 half 1: each row surviving ACL + predicate filtering is an
                    // object this call actually read (covers the `verb-object-query`
                    // fast path, ADR-0071; a no-op for the shared `GET /act` listing use,
                    // which never runs inside a request context — see `observe_read`).
                    observe_read(&path);
                    // restact#449: an inherited value in the row depends on its holder.
                    holders.iter().for_each(|h| observe_read(h));
                    // Fail closed if a column the gate kept is hidden on this row (only a redeploy
                    // racing the scan can do that): its raw value would rank and label the row.
                    if has_col && !order_by.is_some_and(|col| readable.contains_key(col)) {
                        return Err(PageTokenError::StoreUnavailable);
                    }
                    if limit > 0 && out.len() == limit {
                        more = true;
                        break 'fetch;
                    }
                    // The STORED value, by design: the gate above has already dropped `order_by`
                    // unless the caller may see that column on every row, and an inherited value
                    // does not order.
                    let (order_rank, order_value) = match order_by {
                        Some(col) => crate::store::order_key(readable.get(col).filter(|_| has_col)),
                        None => (1, path.clone()),
                    };
                    // Under path order the cursor carries no order value, so the reported one is free to be absent.
                    let order_value = if hidden_col.is_some_and(|col| !readable.contains_key(col)) {
                        String::new()
                    } else {
                        order_value
                    };
                    let mut object = crate::store::QueryObject { path, readable, order_value, order_rank };
                    let weight = weigh_row(&mut object, order_by, project);
                    // The first row always fits.
                    if !out.is_empty() && page_bytes.bytes().saturating_add(weight) > limits.page {
                        more = true;
                        reason = "bytes";
                        break 'fetch;
                    }
                    page_bytes.add(weight);
                    out.push(PageRow { object, members: Some(members), weight });
                }
            }
            if next.is_none() {
                break 'fetch;
            }
            cur = next;
        }
        // Why a page ended short of the data is logged, so a low-yield query that keeps hitting a bound is
        // observable rather than a silent latency floor. Worker stdout is sacred, so a `tracing` event.
        if capped || reason == "bytes" {
            log_short_page(plane_label, reason, scanned, out.len());
        }
        // Sealed (ADR-0071 A1/A6). A capped page resumes past the last row EXAMINED, readable or not, so a
        // long unreadable run keeps advancing; its token hides that row and its size.
        let next_cur = if more {
            out.last().map(|last| self.page_token_key.seal(plane, &identity, &last.cursor())).transpose()?
        } else if capped {
            last_seen.map(|key| self.page_token_key.seal_capped(plane, &identity, &key)).transpose()?
        } else {
            None
        };
        Ok((out, next_cur))
    }

    /// One store call of a listing, under the `op="list"` span and metric. A failure is logged with its cause
    /// and is no page: an empty one cannot be told apart from an empty listing.
    fn listing_call<T>(
        &self,
        plane: &'static str,
        deadline: Option<std::time::Instant>,
        call: impl FnOnce() -> std::io::Result<T>,
    ) -> Result<T, PageTokenError> {
        // ADR-0100 D4: the span covers only the store call, so the per-row `restact.policy` spans stay
        // direct children of `restact.auth`.
        let span = crate::telemetry::facade::store_op_span(self.store.backend_tag(), "list");
        let _entered = span.enter();
        let op_start = std::time::Instant::now();
        let result = call();
        crate::telemetry::facade::record_store_op_duration(
            self.store.backend_tag(),
            "list",
            result.is_ok(),
            op_start.elapsed().as_secs_f64(),
        );
        result.map_err(|e| {
            // A scan the deadline cut short is a timeout, not a store fault.
            if wall_check(deadline).is_err() {
                return PageTokenError::DeadlinePassed;
            }
            // Stderr only (conditional on `RESTACT_LOG`): worker stdout is sacred.
            tracing::error!(
                target: crate::telemetry::facade::TARGET_GUEST_WASM,
                "{} store_error plane={plane} err={e}",
                crate::telemetry::facade::LOG_QUERY,
            );
            PageTokenError::StoreUnavailable
        })
    }

    /// One [`Store::load_rows`](crate::store::Store::load_rows): how many of `paths` it covers, the rows, and what
    /// they hold.
    fn load_prefix(
        &self,
        paths: &[String],
        want: crate::store::Want<'_>,
        bytes: usize,
        deadline: Option<std::time::Instant>,
    ) -> std::io::Result<(usize, Vec<crate::store::QueryRow>, HeldBytes)> {
        let (rows, covered) = self.store.load_rows(paths, want, bytes, deadline)?;
        // A held record or note never judges a row loaded after it.
        ancestor_memo_drop_held();
        let loaded = HeldBytes::of(rows.iter().map(|r| crate::store::loaded_row_size(want, r)).sum());
        Ok((covered, rows, loaded))
    }

    /// One load of a listing, asking for up to `ask` records, which then follows what this load covered.
    /// Returns the keys it covers, the keys still to load, the records and what they hold. A row one of `checks`
    /// judges is shown whole to it, so its load is of whole records.
    #[allow(clippy::type_complexity, clippy::too_many_arguments)]
    fn load_keys<'k>(
        &self,
        plane: &'static str,
        keys: &'k [crate::store::PageKey],
        ask: &mut usize,
        most: usize,
        want: crate::store::Want<'_>,
        checks: Option<&PageChecks<'_>>,
        bytes: usize,
        deadline: Option<std::time::Instant>,
    ) -> Result<
        (&'k [crate::store::PageKey], &'k [crate::store::PageKey], Vec<crate::store::QueryRow>, HeldBytes),
        PageTokenError,
    > {
        wall_check(deadline).map_err(|_| PageTokenError::DeadlinePassed)?;
        let paths: Vec<String> = keys.iter().take(*ask).map(|k| k.path.clone()).collect();
        let judged = |path: &String| checks.is_some_and(|c| c.row(&format!("{path}:get")).is_some());
        let want = if paths.iter().any(judged) { crate::store::Want::All } else { want };
        let (covered, rows, held) =
            self.listing_call(plane, deadline, || self.load_prefix(&paths, want, bytes, deadline))?;
        *ask = if covered < paths.len() { covered.saturating_mul(2) } else { ask.saturating_mul(2).min(most) };
        let (examined, rest) = keys.split_at(covered);
        Ok((examined, rest, rows, held))
    }

    /// Where `token` resumes; `None` is the start. A capped token holds a long sort value cut, so its row is
    /// read for the whole of it. A row that changed since resumes before every value sharing the cut, which
    /// may repeat rows and skips none.
    fn resume_point(
        &self,
        plane: TokenPlane,
        plane_label: &'static str,
        identity: &QueryIdentity<'_>,
        token: &str,
        deadline: Option<std::time::Instant>,
    ) -> Result<Option<crate::store::Cursor>, PageTokenError> {
        use crate::store::{Cursor, PageKey};
        let key = match self.page_token_key.open_position(plane, identity, token)? {
            Position::After(cursor) => return Ok(Some(cursor)),
            Position::Capped(key) => key,
        };
        let Some(col) = identity.order_by else { return Ok(Some(Cursor::new(key.path.clone(), key.path))) };
        if key.digest.is_none() {
            return Ok(Some(Cursor::with_rank(key.value, key.path, key.rank)));
        }
        wall_check(deadline).map_err(|_| PageTokenError::DeadlinePassed)?;
        let attrs = self.listing_call(plane_label, deadline, || self.store.get_attrs(&key.path))?;
        if PageKey::of(Some(col), &key.path, &attrs) == key {
            let (rank, value) = crate::store::order_key(attrs.get(col));
            return Ok(Some(Cursor::with_rank(value, key.path, rank)));
        }
        // Only a string is cut. Descending, the place before all of them is the least string past them.
        let bound = if identity.descending { crate::store::prefix_upper_bound(&key.value) } else { Some(key.value) };
        Ok(bound.map(|value| Cursor::with_rank(value, "", 1)))
    }

    /// A query ordered by `col` where this caller's read of `col` depends on the row (an owner or `prop:`
    /// ACL, declarations that differ, a mount slot). A row the caller may read orders on its stored value;
    /// any other orders as absent, with order-value `text("")`, so a hidden row's place is its path's alone.
    /// Descending reverses the whole order, the path tie-break included.
    ///
    /// The first row of the order can be any row, so the prefix is examined in path order and only the
    /// page's window is kept: the longest head of the readable rows past the token that fits the row count
    /// and `limits.window`, whatever the order they were found in. Past the scan or ancestor-read bound
    /// there is no honest short page (a cursor into an order not yet seen), so the call fails `ScanBound`
    /// instead of ending a page early. The token carries the effective key only, never a stored value the
    /// caller may not read.
    #[allow(clippy::too_many_arguments)]
    fn query_placed(
        &self,
        plane: TokenPlane,
        identity: &QueryIdentity<'_>,
        col: &str,
        limit: usize,
        token: Option<&str>,
        principal: &Principal,
        max_scan: usize,
        limits: &ReadLimits,
        max_ancestor_reads: usize,
        deadline: Option<std::time::Instant>,
        mut reads_at_start: usize,
        project: Projection<'_>,
    ) -> Result<(Vec<PageRow>, Option<String>), PageTokenError> {
        let after: Option<RowPlace> = match token {
            Some(t) => {
                let c = self.page_token_key.open(plane, identity, t)?;
                Some((c.rank, c.order_value, c.path))
            }
            None => None,
        };
        let descending = identity.descending;
        let cmp = |a: (u8, &str, &str), b: (u8, &str, &str)| {
            let o = crate::store::cmp_parts(a, b);
            if descending {
                o.reverse()
            } else {
                o
            }
        };
        let plane_label = match plane {
            TokenPlane::Listing => "listing",
            TokenPlane::Query => "query",
        };
        let want = if limit == 0 { usize::MAX } else { limit.saturating_add(1) };
        let pred = identity.predicate.map(|(k, v)| crate::store::PredMatcher::new(k, v));
        // Kept sorted.
        let mut window: Vec<PageRow> = Vec::new();
        let mut window_bytes = HeldBytes::default();
        // The first place dropped for want of room: a row at it or past it is not on this page.
        let mut dropped: Option<RowPlace> = None;
        let mut cur: Option<crate::store::Cursor> = None;
        let mut scanned = 0usize;
        let mut ask = PLACED_BATCH;
        let mut names = BTreeSet::new();
        let load = project.want(&mut names, principal.subject.as_deref());
        ancestor_memo_clear();
        ancestor_memo_bound(limits.memo);
        loop {
            wall_check(deadline).map_err(|_| PageTokenError::DeadlinePassed)?;
            let q = crate::store::Query {
                prefix: identity.prefix.to_string(),
                order_by: None,
                descending: false,
                predicate: None,
                limit: PLACED_BATCH,
                cursor: cur.take(),
                deadline,
            };
            let (keys, next) = self.listing_call("placed", deadline, || self.store.page_keys(&q))?;
            let mut rest = keys.as_slice();
            while !rest.is_empty() {
                // Made before the load whose rows it judges.
                let loaded_at = Turn::new(&self.registry);
                let (examined, later, rows, _held) =
                    self.load_keys("placed", rest, &mut ask, PLACED_BATCH, load, None, limits.path_batch, deadline)?;
                rest = later;
                let mut rows = rows.into_iter().peekable();
                for key in examined {
                    wall_check(deadline).map_err(|_| PageTokenError::DeadlinePassed)?;
                    if scanned > 0 && scanned.is_multiple_of(PLACED_BATCH) {
                        ancestor_memo_new_window();
                    }
                    if scanned >= max_scan
                        || (scanned > 0 && ancestor_memo_misses().saturating_sub(reads_at_start) >= max_ancestor_reads)
                    {
                        tracing::warn!(
                            target: crate::telemetry::facade::TARGET_GUEST_WASM,
                            "{} scan_bound_hit plane={plane_label} scanned={scanned}",
                            crate::telemetry::facade::LOG_QUERY,
                        );
                        return Err(PageTokenError::ScanBound);
                    }
                    scanned += 1;
                    let Some(row) = rows.next_if(|r| r.path == key.path) else { continue };
                    if !is_addressable_object_path(&row.path) {
                        continue;
                    }
                    // A row loaded again spends no scan, and no ancestor read is charged for it.
                    let mut repeated_from = None;
                    let again = || {
                        repeated_from.get_or_insert_with(ancestor_memo_misses);
                        let one = std::slice::from_ref(key);
                        let bytes = limits.path_batch;
                        let loaded =
                            self.load_keys("placed", one, &mut 1, PLACED_BATCH, load, None, bytes, deadline)?;
                        Ok(loaded.2.into_iter().next())
                    };
                    let judged = settle_row(&loaded_at, row, again, |mut row, turn| {
                        // The order value places the row, so a page cannot do without it.
                        let has_col = Stored::of(Cow::Borrowed(&*row.attrs), &row.left_out, load)
                            .value(col)
                            .map_err(|_| left_out_fault(plane_label))?
                            .is_some();
                        let owner_is_caller = row.attrs.str_of("$owner") == Some(principal.label());
                        let stored = Stored::of(row.attrs.take_or_borrow(), &row.left_out, load);
                        let (keep, turn) = (Keep::Unbounded, Some(turn));
                        let read = self.read_members(&row.path, stored, principal, keep, project, turn);
                        Ok(Some((row.path, has_col, owner_is_caller, read)))
                    })?;
                    if let Some(from) = repeated_from {
                        reads_at_start += ancestor_memo_misses() - from;
                    }
                    let Some((path, has_col, owner_is_caller, read)) = judged else { continue };
                    let (readable, holders, count, listed) = match read {
                        Ok(Members::Readable { attrs, holders, count, listed, .. }) => (attrs, holders, count, listed),
                        Err(Unread::LeftOut) => return Err(left_out_fault(plane_label)),
                        _ => continue,
                    };
                    if !row_is_listed(listed, count, owner_is_caller) {
                        continue;
                    }
                    if pred.as_ref().is_some_and(|p| !p.matches(&readable)) {
                        continue;
                    }
                    observe_read(&path);
                    holders.iter().for_each(|h| observe_read(h));
                    // The stored value, not an inherited or shown one; a row whose column the caller may not
                    // read is absent.
                    let (order_rank, order_value) = crate::store::order_key(readable.get(col).filter(|_| has_col));
                    let object = crate::store::QueryObject { path, readable, order_value, order_rank };
                    let mut row = PageRow { object, members: Some(count), weight: 0 };
                    let side = |of: &RowPlace| cmp(row.place(), (of.0, &of.1, &of.2));
                    if after.as_ref().is_some_and(|a| side(a) != std::cmp::Ordering::Greater)
                        || dropped.as_ref().is_some_and(|d| side(d) != std::cmp::Ordering::Less)
                    {
                        continue;
                    }
                    let at = window.partition_point(|kept| cmp(kept.place(), row.place()) == std::cmp::Ordering::Less);
                    row.weight = weigh_row(&mut row.object, Some(col), project);
                    window_bytes.add(row.weight);
                    window.insert(at, row);
                    // At least one row stays.
                    while window.len() > want || (window.len() > 1 && window_bytes.bytes() > limits.window) {
                        let Some(last) = window.pop() else { break };
                        window_bytes.give_back(last.weight);
                        dropped = Some((last.object.order_rank, last.object.order_value, last.object.path));
                    }
                }
            }
            if next.is_none() {
                break;
            }
            cur = next;
        }
        // The page ends where a plain column's does: at the row count, or before the row that passes the bytes.
        let mut total = 0usize;
        let fit = window
            .iter()
            .take(if limit == 0 { usize::MAX } else { limit })
            .enumerate()
            .take_while(|(at, row)| {
                total = total.saturating_add(row.weight);
                *at == 0 || total <= limits.page
            })
            .count();
        let more = dropped.is_some() || fit < window.len();
        window.truncate(fit);
        if more && (limit == 0 || fit < limit) {
            log_short_page(plane_label, "bytes", scanned, fit);
        }
        let next_cur = if more {
            window.last().map(|last| self.page_token_key.seal(plane, identity, &last.cursor())).transpose()?
        } else {
            None
        };
        Ok((window, next_cur))
    }

    /// Read a bare object's instance-scoped representation as a name→value map,
    /// filtered to what `principal` may read (object-level `$policy.read` gate +
    /// per-property read ACL + value inheritance, ADR-0023/ADR-0031). `None` when
    /// the path is unaddressable, the object **does not exist** (has no local stored
    /// data), or the object-level read is denied. Value inheritance only *enriches*
    /// an existing object's unset declared properties — it never resurrects a
    /// never-created path (the `attrs.is_empty()` guard), so the data plane agrees
    /// with the `GET /act` listing on what exists.
    ///
    /// `Err` is a store fault (`Unavailable`, 503), never "absent": absent and read-denied are
    /// `Ok(None)`.
    pub(crate) fn read_object_checked(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<crate::store::Attrs>, InvokeError> {
        self.registry.judged(|| -> std::result::Result<_, InvokeError> {
            // Reserved internal keys (e.g. `@shared/<def>`) are not addressable
            // objects; reading one directly would bypass the declaring property's
            // ACL (ADR-0023 / review C1+C2).
            if !is_addressable_object_path(object_path) {
                return Ok(None);
            }
            settle_read(&self.registry, |turn| {
                let attrs = self.store.get_attrs(object_path).map_err(|e| store_fault(object_path, "read", &e))?;
                let stored = Stored::whole(Cow::Borrowed(&attrs));
                let members =
                    self.read_members(object_path, stored, principal, Keep::Bounded, Projection::All, Some(turn))?;
                Ok(members.readable().map(|(readable, _)| readable))
            })
        })?
    }

    /// [`read_object_checked`](Self::read_object_checked) that also names the members with a value `principal` may
    /// not read, stored, inherited or default, from the same store reads, for a caller to which "no value" and
    /// "not readable" differ. The names are for the host's own checks and log, never an answer.
    pub(crate) fn read_object_withheld(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<(crate::store::Attrs, Vec<Withheld>)>, InvokeError> {
        self.registry.judged(|| -> std::result::Result<_, InvokeError> {
            if !is_addressable_object_path(object_path) {
                return Ok(None);
            }
            settle_read(&self.registry, |turn| {
                let attrs = self.store.get_attrs(object_path).map_err(|e| store_fault(object_path, "read", &e))?;
                self.read_withheld_from(object_path, &attrs, principal, Some(turn))
            })
        })?
    }

    /// [`read_object_withheld`](Self::read_object_withheld) for a connector or secret reference a call is about to
    /// use. A reader whom only `inherited` admits gets nothing (ADR-0094). Both decisions are made on one stored
    /// record, so a policy narrowed meanwhile is never used through what it said before.
    pub(crate) fn read_object_for_use(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<(crate::store::Attrs, Vec<Withheld>)>, InvokeError> {
        self.registry.judged(|| -> std::result::Result<_, InvokeError> {
            if !is_addressable_object_path(object_path) {
                return Ok(None);
            }
            settle_read(&self.registry, |turn| {
                let attrs = self.store.get_attrs(object_path).map_err(|e| store_fault(object_path, "read", &e))?;
                if attrs.is_empty() {
                    return Ok(None);
                }
                // The resolver has logged the fault.
                let policy = self
                    .policy_for_checked(object_path, &attrs, principal)
                    .map_err(|_| InvokeError::Unavailable("the governing policy could not be resolved".to_string()))?;
                if !policy.allows_use(principal) {
                    return Ok(None);
                }
                self.read_withheld_from(object_path, &attrs, principal, Some(turn))
            })
        })?
    }

    /// What the read core names for one loaded row: members, holders, withheld names, how many members the caller
    /// reads and whether they may list it. `None` where they may not read it.
    #[cfg(test)]
    pub(crate) fn names_of_row(
        &self,
        row: &crate::store::QueryRow,
        want: crate::store::Want<'_>,
        principal: &Principal,
    ) -> Option<String> {
        let stored = || Stored::of(Cow::Borrowed(&*row.attrs), &row.left_out, want);
        let read = self.read_members(&row.path, stored(), principal, Keep::Unbounded, Projection::Names, None);
        let Ok(Members::Readable { attrs, holders, count, hidden, listed }) = read else { return None };
        let mut withheld = self.withheld_members(&row.path, &stored(), &attrs);
        withheld.extend(hidden);
        let members: Vec<&String> = attrs.keys().collect();
        let withheld: Vec<&str> = withheld.iter().map(|w| w.name.as_str()).collect();
        Some(format!("{members:?} held {holders:?} withheld {withheld:?} count {count} listed {listed:?}"))
    }

    fn read_withheld_from(
        &self,
        object_path: &str,
        attrs: &crate::store::Attrs,
        principal: &Principal,
        turn: Option<&Turn<'_>>,
    ) -> std::result::Result<Option<(crate::store::Attrs, Vec<Withheld>)>, InvokeError> {
        let stored = Stored::whole(Cow::Borrowed(attrs));
        let Members::Readable { attrs: readable, hidden, .. } =
            self.read_members(object_path, stored, principal, Keep::Bounded, Projection::All, turn)?
        else {
            return Ok(None);
        };
        let mut withheld = self.withheld_members(object_path, &Stored::whole(Cow::Borrowed(attrs)), &readable);
        withheld.extend(hidden);
        Ok(Some((readable, withheld)))
    }

    /// The stored members a read of `attrs` as `readable` left out. Reserved names and a mount's `value` are never
    /// part of a representation, so they are not withheld from anyone in particular.
    fn withheld_members(
        &self,
        object_path: &str,
        stored: &Stored<'_>,
        readable: &crate::store::Attrs,
    ) -> Vec<Withheld> {
        stored
            .names()
            .into_iter()
            .filter(|name| {
                !readable.contains_key(*name)
                    && !is_reserved_property(name)
                    && !crate::secrets::is_mount_value_member(self.secrets_mount_pattern.as_deref(), object_path, name)
            })
            .map(|name| Withheld { name: name.clone(), place: Place::Record })
            .collect()
    }

    /// Would a direct read of the object at `path` (stored attrs `attrs`, ACL owner
    /// `acl_owner`) return the stored member `name` to `principal`? The one member
    /// gate: the rule resolved registry-wide, `shared` state never part of an
    /// instance representation, every read list evaluated against the object's own
    /// attrs. An undeclared name is public. Does not apply the object-level
    /// `$policy.read` gate; callers do that.
    pub(crate) fn member_read_permitted(
        &self,
        path: &str,
        attrs: &crate::store::Attrs,
        acl_owner: &str,
        name: &str,
        principal: &Principal,
    ) -> bool {
        // undeclared: instance-scoped, public read
        self.registry.resolve_property(path, name).is_none_or(|r| r.admits_member_read(principal, acl_owner, attrs))
    }

    /// A strict ancestor: a memo hit only when stamped after `floor`, the record judged so far, and holding
    /// what `need` asks for, else a fresh store read (see [`AncestorMemo`]). A plain read with no
    /// [`AncestorMemoScope`] open; faults are never memoised, so they fail closed on every call.
    fn ancestor(&self, path: &str, floor: &mut Floor, need: Need<'_>) -> std::io::Result<Ancestor> {
        let hit = ANCESTOR_MEMO.with(|m| {
            let mut m = m.borrow_mut();
            let m = m.as_mut()?;
            let (stamp, found) = m.answer(path, floor.held, need)?;
            floor.held = stamp;
            m.count(path, floor, need, &found.governance);
            Some(found)
        });
        if let Some(found) = hit {
            return Ok(found);
        }
        let record = std::rc::Rc::new(self.store.get_attrs(path)?);
        let (governance, parsed) = Governance::of(&record, self.policy_inheritance);
        let (inherit, policy) = parsed.map_or((None, None), |(inherit, policy)| (Some(inherit), Some(policy)));
        let found = Ancestor { governance, record: Some(record), policy, inherit, bytes: 0 };
        with_memo(|m| {
            m.count(path, floor, need, &found.governance);
            floor.held = m.keep(path, found.clone());
        });
        Ok(found)
    }

    /// Whether `inherited` in the list of the record `attrs` at `path` takes `p` in, for [`Self::reference_reads`];
    /// `None` where a record above cannot be judged.
    #[cfg(test)]
    fn reference_takes(
        &self,
        path: &str,
        attrs: &crate::store::Attrs,
        p: &Principal,
    ) -> std::result::Result<Option<bool>, InvokeError> {
        use crate::store::{parse_object_policy, Inherit};
        let raw: serde_json::Value =
            attrs.str_of("$policy").and_then(|t| serde_json::from_str(t).ok()).unwrap_or_default();
        if !raw["read"].as_array().is_some_and(|l| l.iter().any(|w| w == "inherited")) {
            return Ok(Some(false));
        }
        let mut found = None;
        for ancestor in ancestor_paths(path) {
            let above = self.store.get_attrs(&ancestor).map_err(|e| store_fault(&ancestor, "read", &e))?;
            if !above.contains_key("$policy") {
                continue;
            }
            let rule = above.str_of("$policy").and_then(parse_object_policy);
            if self.policy_inheritance {
                match &rule {
                    None => return Ok(None),
                    Some(r) if r.inherit == Inherit::Folder => {
                        found = Some((ancestor, above, rule));
                        break;
                    }
                    Some(_) => {}
                }
            }
            if found.is_none() {
                found = Some((ancestor, above, rule));
                if !self.policy_inheritance {
                    break;
                }
            }
        }
        let Some((at, record, rule)) = found else { return Ok(Some(false)) };
        let Some(rule) = rule else { return Ok(None) };
        if !matches!(rule.inherit, Inherit::Read | Inherit::ReadAndList)
            && !(self.policy_inheritance && rule.inherit == Inherit::Folder)
        {
            return Ok(Some(false));
        }
        if record.get("$owner").is_some_and(|v| !v.is_string()) {
            return Ok(None);
        }
        let owner = record.str_of("$owner").unwrap_or("anonymous");
        let listed = rule.to_policy().allows_read_ctx(p, owner, Some(&record));
        Ok(self.reference_takes(&at, &record, p)?.map(|more| more || listed))
    }

    /// [`reference_rule`](Self::reference_rule), refusing an object whose own `$owner` is corrupt, but only once
    /// what the rule asks above could be read.
    #[cfg(test)]
    fn reference_reads(
        &self,
        path: &str,
        attrs: &crate::store::Attrs,
        p: &Principal,
    ) -> std::result::Result<bool, InvokeError> {
        let allowed = self.reference_rule(path, attrs, p)?;
        Ok(allowed && !attrs.get("$owner").is_some_and(|v| !v.is_string()))
    }

    /// The object-level read rule of ADR-0226, written out for the reference walk so it shares nothing with the
    /// resolver: an own `$policy`, else a marked folder above, else what the nearest folder with one hands down.
    #[cfg(test)]
    fn reference_rule(
        &self,
        path: &str,
        attrs: &crate::store::Attrs,
        p: &Principal,
    ) -> std::result::Result<bool, InvokeError> {
        use crate::store::{parse_object_policy, Attrs, Inherit};
        let malformed_owner = |a: &Attrs| a.get("$owner").is_some_and(|v| !v.is_string());
        let parsed = |a: &Attrs| a.str_of("$policy").and_then(parse_object_policy);
        let owner_of = |a: &Attrs| a.str_of("$owner").unwrap_or("anonymous").to_string();
        let judged = |at: &str, a: &Attrs| {
            let listed = parsed(a).is_some_and(|r| r.to_policy().allows_read_ctx(p, &owner_of(a), Some(a)));
            self.reference_takes(at, a, p).map(|more| more.is_some_and(|more| more || listed))
        };
        if attrs.contains_key("$policy") {
            return if malformed_owner(attrs) { Ok(false) } else { judged(path, attrs) };
        }
        let owner = owner_of(attrs);
        let owns = p.subject.as_deref() == Some(owner.as_str());
        if owns && !self.policy_inheritance {
            return Ok(true);
        }
        let mut nearest = None;
        for ancestor in ancestor_paths(path) {
            let above = self.store.get_attrs(&ancestor).map_err(|e| store_fault(&ancestor, "read", &e))?;
            if !above.contains_key("$policy") {
                continue;
            }
            if self.policy_inheritance {
                match parsed(&above) {
                    None => return Ok(false),
                    Some(r) if r.inherit == Inherit::Folder => {
                        return if malformed_owner(&above) { Ok(false) } else { judged(&ancestor, &above) };
                    }
                    Some(_) => {}
                }
            }
            if nearest.is_none() {
                nearest = Some((ancestor, above));
                if !self.policy_inheritance {
                    break;
                }
            }
        }
        let unwritten = owns || owner == "anonymous";
        let Some((at, folder)) = nearest else { return Ok(unwritten) };
        let Some(record) = parsed(&folder) else { return Ok(false) };
        if !matches!(record.inherit, Inherit::Read | Inherit::ReadAndList) {
            return Ok(unwritten);
        }
        let folder_owner = owner_of(&folder);
        let listed = record.to_policy().allows_read_ctx(p, &folder_owner, Some(&folder));
        let more = self.reference_takes(&at, &folder, p)?;
        Ok(!malformed_owner(&folder) && more.is_some_and(|more| more || owns || listed))
    }

    /// The reference walk the differential test holds [`ExecCtx::inherit_pass`] against: one property at a time,
    /// each candidate holder judged by a gate walk of its own. `table` holds every instance declaration in force,
    /// all at one depth; the walk asks every list in it itself, so it shares no rule with what it checks.
    #[cfg(test)]
    fn inherited_holder_value_over(
        &self,
        object_path: &str,
        table: &[&PropertyDef],
        name: &str,
        principal: &Principal,
        held: Held<'_>,
    ) -> std::result::Result<Option<(String, serde_json::Value)>, InvokeError> {
        let _memo = AncestorMemoScope::open();
        let mut floor = ancestor_memo_floor(object_path);
        for ancestor in &ancestor_paths(object_path) {
            // Read before the mount skip, so a fault on the slot fails closed.
            if held.deleted_bound == Some(ancestor.as_str()) {
                continue;
            }
            let buf = held.foreign.get(ancestor);
            let stored;
            let attrs = match buf {
                Some(b) => &b.attrs,
                None => {
                    let found = self
                        .ancestor(ancestor, &mut floor, Need::Record)
                        .map_err(|e| store_fault(ancestor, "read", &e))?;
                    let Some(record) = found.record else { continue };
                    stored = record;
                    &*stored
                }
            };
            if crate::secrets::is_mount_value_member(self.secrets_mount_pattern.as_deref(), ancestor, name) {
                continue;
            }
            let Some(v) = attrs.get(name) else { continue };
            // A buffered creation is its creator's, to the read gate too.
            let creator = buf.is_some_and(|b| b.pending_create).then(|| principal.label());
            // A holder with a corrupt `$owner` supplies nobody, whatever stands above it.
            if attrs.get("$owner").is_some_and(|v| !v.is_string()) {
                continue;
            }
            if !self.reference_reads(ancestor, &as_created(attrs, creator), principal)? {
                continue;
            }
            let h_owner = acl_owner_of(attrs, creator);
            let declared = |n: &str| table.iter().filter(|d| d.name == n).collect::<Vec<_>>();
            // An undeclared member is public.
            let member = |n: &str| declared(n).iter().all(|d| d.acl.allows_read_ctx(principal, &h_owner, Some(attrs)));
            let mut ctx: crate::store::Attrs = BTreeMap::new();
            for s in declared(name).iter().flat_map(|d| &d.acl.read) {
                if let Subject::Prop(x) = s {
                    if let Some(xv) = attrs.get(x) {
                        if member(x) {
                            ctx.insert(x.clone(), xv.clone());
                        }
                    }
                }
            }
            if !declared(name).iter().all(|d| d.acl.allows_read_ctx(principal, &h_owner, Some(&ctx))) {
                continue;
            }
            if !member(name) {
                continue;
            }
            return Ok(Some((ancestor.clone(), v.clone())));
        }
        Ok(None)
    }

    /// The read-ACL filter core of [`read_object_checked`](Self::read_object_checked), operating on
    /// an ALREADY-LOADED attribute map — so a caller that has the attrs in hand (the
    /// `query_objects` candidate rows) filters without a second `get_attrs`. The
    /// caller must have confirmed `object_path` is addressable; the same
    /// existence / `$policy.read` / per-property-ACL / value-inheritance logic as
    /// `read_object` applies, so there is exactly ONE security implementation.
    pub(crate) fn read_object_from_attrs(
        &self,
        object_path: &str,
        attrs: &crate::store::Attrs,
        principal: &Principal,
    ) -> std::result::Result<Option<crate::store::Attrs>, InvokeError> {
        Ok(self.read_object_from_attrs_held(object_path, attrs, principal)?.map(|(readable, _)| readable))
    }

    /// [`read_object_from_attrs`](Self::read_object_from_attrs) that also returns the
    /// path of each holder that supplied an inherited value, so a capability read
    /// surface can record exactly those in the read set (restact#449).
    ///
    /// `Err` is a store fault on the governing-policy or inherited-value walk (`Unavailable`),
    /// never an absent or denied read, or `memory-limit` past the bound on inherited values.
    pub(crate) fn read_object_from_attrs_held(
        &self,
        object_path: &str,
        attrs: &crate::store::Attrs,
        principal: &Principal,
    ) -> std::result::Result<Option<(crate::store::Attrs, Vec<String>)>, InvokeError> {
        let stored = Stored::whole(Cow::Borrowed(attrs));
        let members = self.read_members(object_path, stored, principal, Keep::Bounded, Projection::All, None)?;
        Ok(members.readable())
    }

    /// The read core. `keep` bounds the inherited values and `project` says what is kept of the members;
    /// neither changes what is decided. An owned record gives its values up without a copy. `turn` is told the
    /// names the answer was judged by.
    fn read_members(
        &self,
        object_path: &str,
        stored: Stored<'_>,
        principal: &Principal,
        keep: Keep,
        project: Projection<'_>,
        turn: Option<&Turn<'_>>,
    ) -> std::result::Result<Members, Unread> {
        // Existence is "has its own stored data" (ADR-0031). An object with NO local
        // attrs has never been created, so it is absent — `None` → 404, consistent
        // with the `GET /act` listing (`list_objects`, which only enumerates objects
        // that hold stored data). This guard MUST precede value inheritance below:
        // inheritance only *enriches* an existing object's unset declared
        // properties; it must never make a never-created path readable just because
        // some ancestor/prototype declares an `inherit` default. (`object_policy`
        // and `object_delete` apply the same `attrs.is_empty()` existence test.)
        if stored.is_empty() {
            return Ok(Members::Denied { unresolvable: false, listed: false });
        }
        // The owner and the gate are read from these, whatever the load was asked for.
        stored.value("$owner")?;
        stored.value("$policy")?;
        // F1: the `owner` matcher in a property ACL is the OBJECT's
        // `$owner` (ownerless objects are owned by `anonymous`, ADR-0111), never the
        // declaring verb's owner.
        let acl_owner = acl_owner_of(&stored.attrs, None);
        // Value inheritance (ADR-0031, ADR-0112 A1): a declared `inherit`
        // property this object does NOT store takes the nearest ancestor value that
        // `principal` could read on that ancestor (gated at the holder), else the
        // declared `default`, which is gated by the rule in effect at this object.
        let rules = self.registry.effective_properties(object_path);
        let wanted: Vec<&PropertyRule> = rules.iter().filter(|r| r.inherits() && !stored.holds(r.name())).collect();
        // Object-level read gate (ADR-0062, ADR-0226): the effective `$policy.read` gates the whole object,
        // above the per-property ACLs below. A denial reads as absent (`404`, and left out of `GET /act`), so
        // it is no existence oracle.
        // What the rules below ask of a `prop:` name, each list read once.
        let asked: BTreeSet<&str> = rules.iter().flat_map(PropertyRule::read_prop_names).collect();
        let named = stored.naming(principal, &asked);
        let gate = stored.gate(principal);
        let ask = Ask {
            path: object_path,
            principal,
            held: Held::NOTHING,
            keep,
            project,
            gate: Some(&gate),
            defaults: Some((&named, &acl_owner)),
        };
        let pass = self.inherit_pass(ask, &wanted);
        drop(gate);
        // Asked for a refusal as for an answer; a store fault is returned at once.
        if let Some(turn) = turn.filter(|_| !matches!(pass, Err(PassError::Failed(_)))) {
            // A name stored here, and one looked for above with what its read lists take by `prop:` there. The rule
            // of a name that is neither decides nothing.
            let held = stored.attrs.keys().chain(stored.left_out.0.keys()).map(String::as_str);
            let held = held.filter(|name| !is_reserved_property(name));
            let above = wanted.iter().flat_map(|r| std::iter::once(r.name()).chain(r.read_prop_names()));
            turn.check(object_path, held.chain(above));
        }
        let (inherited, hidden, listed) = match pass? {
            Pass::Denied { unresolvable, listed } => return Ok(Members::Denied { unresolvable, listed }),
            Pass::Admitted { members, hidden, listed } => (members, hidden, listed),
        };
        // Per-property read filter: each stored name is judged by its own rule, since a concrete
        // object's keys may be declared by different verbs.
        let admits = |name: &str| {
            // A mount slot's value lives only in the backend: a `value` member stored
            // before the mount was configured is never returned.
            if crate::secrets::is_mount_value_member(self.secrets_mount_pattern.as_deref(), object_path, name) {
                return false;
            }
            // Reserved system fields (e.g. `$owner`, `$policy`) are never part of
            // the representation (concepts §13 / ADR-0023 / ADR-0031) — EXCEPT
            // the founding `$create_time`/`$update_time` OUTPUT-ONLY system
            // fields (draft §Representations: "RFC 3339 timestamps
            // (output-only)"), which a server MAY surface in the representation
            // when it writes them — unlike `$policy`/`$owner`, the draft does
            // NOT exclude them (§Representations: "`$policy` and `$owner`...
            // are NOT returned in the representation", implying other system
            // fields a server chooses to surface ARE). Nothing in this host
            // writes them except the mediated secrets mount (ADR-0087 R1), so
            // this carve-out is inert on every other object — no other write
            // path ever stores these two names, so no other GET can change.
            if is_reserved_property(name) {
                return name == "$create_time" || name == "$update_time";
            }
            // [`Self::member_read_permitted`] over the rules this read already holds.
            rule_named(&rules, name).is_none_or(|r| r.admits_member_read(principal, &acl_owner, &named))
        };
        // A left-out member counts as any other. An answer that names one has no value to give, unless names are all
        // it gives.
        let mut names_alone = Vec::new();
        let mut left_count = 0;
        for name in stored.valueless().filter(|name| admits(name)) {
            left_count += 1;
            if project.lists(name) {
                if !matches!(project, Projection::Names) {
                    return Err(Unread::LeftOut);
                }
                names_alone.push((name.clone(), serde_json::Value::Null));
            }
        }
        // One verdict per value held, in key order.
        let admitted: Vec<bool> = stored.attrs.keys().map(|name| stored.want.builds(name) && admits(name)).collect();
        let count = admitted.iter().filter(|a| **a).count() + left_count + inherited.len();
        let mut admitted = admitted.into_iter();
        let attrs = stored.attrs;
        let mut readable: crate::store::Attrs = match attrs {
            Cow::Owned(mut own) => {
                #[cfg(test)]
                MEMBERS_COPIED.with(|c| c.set((c.get().0 + 1, c.get().1)));
                // `retain` visits in key order, as the verdicts were taken.
                own.retain(|name, value| {
                    let listed = admitted.next() == Some(true) && project.lists(name);
                    if listed && matches!(project, Projection::Names) {
                        *value = serde_json::Value::Null;
                    }
                    listed
                });
                own
            }
            Cow::Borrowed(stored) => stored
                .iter()
                .zip(admitted)
                .filter(|((name, _), admitted)| *admitted && project.lists(name))
                .map(|((name, value), _)| {
                    let kept = project.keep_value(value);
                    #[cfg(test)]
                    MEMBERS_COPIED.with(|c| c.set((c.get().0, c.get().1 + usize::from(!kept.is_null()))));
                    (name.clone(), kept)
                })
                .collect(),
        };
        readable.extend(names_alone);
        let mut holders: Vec<String> = Vec::new();
        for member in inherited {
            if let Some(holder) = member.holder {
                if !holders.contains(&holder) {
                    holders.push(holder);
                }
            }
            if project.lists(&member.name) {
                readable.insert(member.name, member.value);
            }
        }
        // The object exists (the `attrs.is_empty()` guard above already returned for a
        // never-created path), so it is always readable here — even when `readable` is
        // empty because every property was ACL-filtered or is `shared`-scoped. That
        // matches the listing convention: an object you own but can read no property
        // of still exists (a `{}` representation), it is just omitted from `GET /act`
        // (which requires a non-empty readable map).
        Ok(Members::Readable { attrs: readable, holders, count, hidden, listed })
    }

    /// Every client-addressable object path that has stored data, sorted. The
    /// store returns raw keys (concrete paths AND internal `@shared/<def>` keys);
    /// the `@`-namespace keys are filtered out (ADR-0028). Read-ACL filtering is
    /// applied per object by the caller.
    ///
    /// `Err` is a store fault listing the objects (`Unavailable`), never an empty list.
    #[cfg(test)]
    pub(crate) fn object_paths_checked(&self) -> std::result::Result<Vec<String>, InvokeError> {
        let mut paths: Vec<String> = self
            .store
            .list_objects()
            .map_err(|e| store_fault("(object listing)", "read", &e))?
            .into_iter()
            .filter(|p| is_addressable_object_path(p))
            .collect();
        paths.sort();
        Ok(paths)
    }

    /// Merge `incoming` into a bare object's instance-scoped data, honoring each
    /// property's write ACL, `final`, and scope, the object-level `$policy.write`
    /// for undeclared properties, first-writer-owns, and the per-object size caps.
    /// Held under the object's per-key lock so the read-modify-write is atomic and
    /// the deadlock-safety rule (no lock across a nested invocation) is preserved.
    /// Backs both the data plane (`object_put`) and `object.set-at`.
    /// Returns whether the object was **newly created** by this write (no prior
    /// stored data), decided under the object lock — the data plane uses it to fire
    /// the right lifecycle hook (ADR-0035) without a racy pre-read.
    /// The reload, validate, merge and persist of one object write. The CALLER holds
    /// `object_path`'s write lock for the whole call (it is not reentrant, so this never
    /// takes it) and fires the lifecycle hooks after releasing it. Returns whether the
    /// write created the object (no stored data before it) and the row it stored, `None`
    /// when it wrote nothing.
    #[allow(clippy::too_many_arguments)]
    fn write_object_props_held(
        &self,
        object_path: &str,
        principal: &Principal,
        incoming: &crate::store::Attrs,
        removals: &BTreeSet<String>,
        never_creates: bool,
        precondition: Option<&WritePrecondition>,
        actor: Option<&str>,
        origin: CreateOrigin,
        pending: u64,
        check_only: bool,
        host_row: bool,
        since: Option<&crate::registry::TrailMark>,
        hold: &mut GovernorHold<'_>,
        met: &MetHidden,
    ) -> std::result::Result<(bool, Option<crate::store::Attrs>), InvokeError> {
        let caller = principal.label();
        // restact#784: a verb never removes a reserved name (the capability layer refuses it
        // too). Before any store read, so an absent and an existing object answer alike.
        // `never_creates` is the verb tier's removal and update: `not-found` where nothing is stored.
        if never_creates {
            if let Some(n) = removals.iter().find(|n| is_reserved_property(n)) {
                return Err(InvokeError::Forbidden(format!("'{n}' is in a reserved namespace")));
            }
        }
        // A removal is authorized exactly as a write of the same name (ADR-0127 D2), so the
        // authority gates below see each removed name as a member being written. The creation
        // rules, which ask whether the write carries its own `$policy`, see `incoming` alone.
        // Refusals independent of stored state come first, so they answer alike
        // for an existing unreadable object and an absent path.
        // The host's own rows hold no caller content, so only another write meets the mount.
        if !host_row {
            self.below_mount_refusal(object_path)?;
        }
        write_stateless_refusal(&self.registry, object_path, &with_removals(incoming, removals, false))?;
        let mut fresh = self.store.get_attrs(object_path).map_err(|e| store_fault(object_path, "read", &e))?;
        let was_created = fresh.is_empty();
        // A verb-tier removal or update (ADR-0127 D1, ADR-0230) never creates: no object stored is
        // `not-found`, decided before authority, as the free path answers.
        if never_creates && was_created {
            return Err(InvokeError::NotFound);
        }
        // What the same request's precondition answers at a path with nothing stored.
        let free_check = |empty: &crate::store::Attrs| match precondition {
            Some(pre) => self.check_write_precondition(object_path, principal, empty, pre),
            None => Ok(()),
        };
        let free_pre: FreePre<'_> = Some(&free_check);
        // ADR-0087 / spec secrets: a NEW object under the secrets mount is
        // born owner-only in its creating write, whatever the body — a
        // value-less `PUT {}` included, which would otherwise leave an
        // `$owner`-only slot inheriting the workspace grant (editors could
        // read its metadata and substitute its value). A creating write
        // carrying its OWN `$policy` stands only when owner-only (refused below). Stamped
        // here, UNDER the lock and BEFORE the gates below, so creation-admission
        // (self-anchoring) and the manage-tightening gate see exactly what the
        // creating seal (`secret_seal`) presents.
        let mut incoming = incoming.clone();
        let mut removals = removals.clone();
        // The creation gate's test, not `fresh.is_empty()` (`was_created`, kept for the lifecycle hook): a
        // stored slot with neither `$owner` nor `$policy` is born closed too.
        let mount_birth = decided_as_creation(&fresh) && self.is_secret_mount_path(object_path);
        let birth_stamped = mount_birth && !incoming.contains_key("$policy");
        if birth_stamped {
            incoming.insert("$policy".to_string(), serde_json::Value::from(crate::secrets::birth_policy_json()));
        }
        // A policy-less creating write has no policy to remove: `"$policy": null` is `PUT {}`
        // there (ADR-0127 D4), and on the mount the birth policy stamped above stands.
        if birth_stamped || fresh.is_empty() {
            removals.remove("$policy");
        }
        let removes_policy = removals.contains("$policy");
        let (gate_anchor, missing) = if was_created {
            // Nothing is stored, so the list decides whether this caller may create here.
            let members = with_removals(&incoming, &removals, false);
            let mut creation = Creation {
                incoming: Some(&members),
                pre: free_pre,
                host_row,
                ..Creation::new(object_path, principal, origin, origin_site(origin))
            };
            self.admit(AUTHORITY, &mut creation)?;
            creation.governors
        } else {
            // Creation-admission (ADR-0062 rule 5, ADR-0085), for a stored object decided as a creation: a
            // no-op for any other. Placed before the precondition's comparison, so a CAS create under a
            // governed anchor still passes the admission gate.
            let gated = |e: InvokeError| self.hidden_gate_refusal(object_path, &fresh, principal, never_creates, e);
            let governors = self
                .creation_gate_anchor(object_path, &fresh, principal, incoming.contains_key("$policy"), false)
                .map_err(gated)?;
            // Setting `$policy` is the owner's act (the nearest marked anchor's owner under governance;
            // ADR-0062 Q3, ADR-0200), decided by `may_set_policy`.
            // The readability decision comes first: a caller who may not read an
            // existing object is answered as for an absent one, by these gates too.
            let effective = self.write_policy(object_path, &fresh, principal);
            effective.require_resolved().map_err(gated)?;
            // A refusal to a caller who may not read a stored object is answered as at an empty path.
            // For a write that never creates that is `not-found`.
            let hide = |e: InvokeError| -> InvokeError {
                let e = gated(e);
                if never_creates {
                    e
                } else {
                    self.hide_unreadable(&effective, &fresh, principal, e, || met.refuse())
                }
            };
            let policy_write_authorized = if incoming.contains_key("$policy")
                || removes_policy
                || (self.is_secret_mount_path(object_path) && effective.judged_as_creation(&fresh, principal))
            {
                // The hidden presentation alone asks the absent-path question (empty attrs); the stored
                // object's own owner counts only when this write carries or removes `$policy`.
                let gate_attrs = if incoming.contains_key("$policy") || removes_policy {
                    fresh.clone()
                } else {
                    crate::store::Attrs::new()
                };
                self.authorize_policy_write(object_path, &gate_attrs, principal).map_err(hide)?
            } else {
                false
            };
            let judged = check_object_write(
                &self.registry,
                object_path,
                principal,
                &fresh,
                &with_removals(&incoming, &removals, false),
                &effective,
                WriteFlags { policy_write_authorized, pending_create: false },
            );
            // ADR-0042: a verb's write, after its authority and before `final`. A `set-at-if` caller who may
            // not read the property keeps its `precondition-failed`.
            if matches!(origin, CreateOrigin::VerbFrame)
                && !host_row
                && matches!(judged, Ok(()) | Err(InvokeError::PropertyFinal(_)))
            {
                if let Err(e) = super::member_list::check_all(&fresh, incoming.keys().chain(&removals), &incoming) {
                    return Err(match precondition {
                        Some(WritePrecondition::Cas { compare, called, .. })
                            if !self.may_read_property(object_path, compare, principal, &fresh)? =>
                        {
                            cas_unmet(called, compare, object_path)
                        }
                        _ => e,
                    });
                }
            }
            judged.or_else(|e| {
                Err(match (e, precondition) {
                    // A compare-and-swap on a final property would tell a non-reader the member is already set.
                    (InvokeError::PropertyFinal(m), Some(WritePrecondition::Cas { compare, called, .. })) => {
                        if self.may_read_property(object_path, compare, principal, &fresh)? {
                            hide(InvokeError::PropertyFinal(m))
                        } else {
                            cas_unmet(called, compare, object_path)
                        }
                    }
                    (e, _) => hide(e),
                })
            })?;
            drop(effective);
            // Atomic precondition (ADR-0061 CAS): evaluated against the freshly-
            // reloaded committed state UNDER this lock, so an `If-Match` / `set-at-if`
            // CAS check and the write it guards are one indivisible compare-and-swap.
            // Object authority comes first: a caller who may not write (or may not
            // even read) the object is answered by the gates above, never by a
            // comparison that would tell them whether the stored value matched.
            if let Some(pre) = precondition {
                self.check_write_precondition(object_path, principal, &fresh, pre)?;
            }
            // A verb-tier removal that finds nothing to remove changes nothing: no write, no stamp,
            // no event, no hook (ADR-0127 D5).
            if never_creates && !removals.is_empty() && !removals.iter().any(|n| fresh.contains_key(n)) {
                return Ok((false, None));
            }
            // ADR-0087 R1: a reference is born owner-only. `mount_birth` was read
            // under this lock; the hidden answer gives a non-reader the same.
            if mount_birth {
                if let Some(detail) = crate::secrets::birth_policy_refusal(incoming.str_of("$policy")) {
                    return Err(InvokeError::BadRequest(detail));
                }
            }
            governors
        };
        // Below a governing anchor the anchor's policy decides, so a list handed down there would decide nothing
        // (ADR-0226). After the authority decision, so only a writer learns that an anchor is above.
        if self.policy_inheritance
            && incoming.str_of("$policy").is_some_and(crate::store::object_policy_hands_down)
            && self.nearest_marked_anchor(object_path).map_err(|e| self.anchor_walk_refusal(object_path, &e))?.is_some()
        {
            return Err(InvokeError::BadRequest(
                "'$policy' may not carry an inherit array below a governing anchor, whose policy decides there"
                    .to_string(),
            ));
        }
        // ADR-0127 D4: removing `$policy` leaves the object without a policy of its own, which
        // some paths never allow. Decided after the authority decision, on the path.
        if removes_policy {
            if self.is_secret_mount_path(object_path) {
                return Err(InvokeError::Refused {
                    code: "invalid-input".to_string(),
                    detail: format!(
                        "'{object_path}' is on the secrets mount and cannot lose its policy; \
                         a slot is always owner-governed"
                    ),
                });
            }
            if let Some(e) =
                crate::egress::connector_birth_refusal(self.egress_connector_prefix.as_deref(), object_path, true, None)
            {
                return Err(InvokeError::Refused { code: e.code.to_string(), detail: e.detail });
            }
            if self.governed_creation
                && self
                    .nearest_marked_anchor(object_path)
                    .map_err(|e| self.anchor_walk_refusal(object_path, &e))?
                    .is_none()
            {
                return Err(InvokeError::Forbidden(format!(
                    "'{object_path}' requires a governing anchor or a '$policy' of its own"
                )));
            }
        }
        let policy_before = fresh.get("$policy").cloned();
        let read_props = crate::replay_floor::ReadProps::of(&fresh);
        for (name, value) in &incoming {
            fresh.insert(name.clone(), value.clone());
        }
        for name in &removals {
            fresh.remove(name);
        }
        // ADR-0111 D1 / restact#254 F1: ownership is recorded on CREATE only. A
        // write to an existing ownerless (legacy) object never records its writer
        // as owner -- that object stays owned by the anonymous identity.
        if was_created {
            fresh.entry("$owner".to_string()).or_insert_with(|| caller.to_string().into());
        }
        // ADR-0031: `owner` in a rule is the object's owner, so anybody else who sets one names every list.
        // A host row's rule is the host's own.
        if !host_row {
            if let Some(rule) = incoming.str_of("$policy").filter(|_| !owns(principal, &fresh)) {
                if let Some(detail) = crate::write_rules::unnamed_lists_refusal(rule) {
                    return Err(InvokeError::BadRequest(detail));
                }
            }
        }
        let newly = self.newly_governed(was_created, policy_before.as_ref(), fresh.get("$policy"));
        // No `$policy` is left where there was one, or none was ever there.
        let removed_policy = policy_before.is_some() && !fresh.contains_key("$policy");
        let unruled = !fresh.contains_key("$policy") && (was_created || removed_policy);
        // Its own list now takes the readers from above, and did not before.
        let joins = takes_from_above(fresh.get("$policy")) && !takes_from_above(policy_before.as_ref());
        // ADR-0209: the hold comes before the count and the guard, so a pass that stops there leaves
        // nothing behind.
        let mut hold_rule = || {
            if check_only || !(newly || was_created || unruled || joins) {
                return Ok(true);
            }
            // A creation with its own `$policy` is not under the anchor, but still holds its parents.
            let anchor = match newly {
                false => None,
                true if was_created => gate_anchor.clone(),
                true => self.marked_anchor_path(object_path)?,
            };
            let governor = match anchor {
                // Where nothing hands down, `inherited` admits nobody, so it opens nothing.
                None if unruled || joins => {
                    self.exposing_folder(object_path, unruled && (removed_policy || open_to_all(&fresh)))?
                }
                anchor => anchor,
            };
            let marked_birth = self.marked_birth(was_created, fresh.get("$policy"));
            hold.admit(object_path, governor.as_deref(), &missing, marked_birth, principal)
        };
        // After every authorization check, before the stamps and the store write.
        let mut write = Creation {
            creates: was_created,
            pending,
            sized: Some(SizedRow { base: &fresh, extra: None, stamps_owner: false }),
            no_subject: check_only,
            hold: Some(&mut hold_rule),
            ..Creation::new(object_path, principal, origin, origin_site(origin))
        };
        if let Admitted::RunAgain = self.admit(ADMISSION, &mut write)? {
            return Ok((was_created, None));
        }
        // After every check of the caller's: a value whose declaration was removed since its copy was loaded.
        if since.is_some_and(|since| super::gone_value(self, object_path, incoming.keys(), since)) {
            return Err(super::redeclared());
        }
        // ADR-0109 D10: provenance is stamped into the very map `put_attrs`
        // writes below, so it commits atomically with the write it describes,
        // on every backend; a refusal above returned before this line. The
        // actor is the delegation record of the write's frame or request.
        crate::provenance::stamp(&mut fresh, principal.subject.as_deref(), actor, was_created);
        // ADR-0158 D1(a): any change to the stored `$policy` (set, changed, removed, or present on
        // creation) moves the object's replay floor, in the same write.
        // One to who may list it moves nothing: a stream with replay asks for `read` (ADR-0228).
        if crate::replay_floor::policy_moves(policy_before.as_ref(), fresh.get("$policy")) {
            self.stamp_replay_floor(object_path, &mut fresh)?;
        } else if read_props.changed_in(&fresh) {
            // ADR-0158 D11: so does a change to a property its own `prop:` read matcher names.
            self.stamp_prop_replay_floor(object_path, &mut fresh)?;
        }
        // ADR-0100 D4: `restact.store.op` wraps the actual store write —
        // this is the SHARED core behind the data-plane `PUT`/`If-Match` and
        // the verb-tier `object.set-at`/`object.set-at-if`, so one wiring site
        // covers both. A precondition present (whole-object `If-Match` or a
        // per-property CAS) records `op="cas"` (D4's closed enum distinguishes
        // a compare-and-swap from a plain unconditional `put`).
        let op = if precondition.is_some() { "cas" } else { "put" };
        let span = crate::telemetry::facade::store_op_span(self.store.backend_tag(), op);
        let _entered = span.enter();
        let op_start = std::time::Instant::now();
        let result = self.store.put_attrs(object_path, &fresh).map_err(|e| store_fault(object_path, "write", &e));
        crate::telemetry::facade::record_store_op_duration(
            self.store.backend_tag(),
            op,
            result.is_ok(),
            op_start.elapsed().as_secs_f64(),
        );
        result?;
        Ok((was_created, Some(fresh)))
    }

    /// Writes one of the host's own rows (the LLM budget ledger). Such a row is not an object, so the
    /// new-object depth limit does not apply: never write a caller's object through this.
    pub(crate) fn write_host_row(
        &self,
        object_path: &str,
        principal: &Principal,
        incoming: crate::store::Attrs,
        precondition: Option<WritePrecondition>,
    ) -> std::result::Result<bool, InvokeError> {
        self.write_object_props_row(
            object_path,
            principal,
            incoming,
            &BTreeSet::new(),
            false,
            precondition,
            CreateOrigin::VerbFrame,
            0,
            false,
            true,
            None,
        )
        .map(|(created, _)| created)
    }

    /// The object write core's entry. A **precondition** (a data-plane `If-Match`, a verb's `set-at-if`) is
    /// evaluated inside the object's write lock, so check and write are one compare-and-swap on every
    /// backend (ADR-0061). Every verb, hook and native-verb write has `origin` `VerbFrame`; only a direct
    /// request can carry an exemption.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn write_object_props_as(
        &self,
        object_path: &str,
        principal: &Principal,
        incoming: crate::store::Attrs,
        removals: &BTreeSet<String>,
        never_creates: bool,
        precondition: Option<WritePrecondition>,
        origin: CreateOrigin,
        pending: u64,
    ) -> std::result::Result<bool, InvokeError> {
        self.write_object_props_mode(
            object_path,
            principal,
            incoming,
            removals,
            never_creates,
            precondition,
            origin,
            pending,
            false,
        )
    }

    /// [`Self::write_object_props_as`]; `check_only` runs every check and refuses where the write would commit.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn write_object_props_mode(
        &self,
        object_path: &str,
        principal: &Principal,
        incoming: crate::store::Attrs,
        removals: &BTreeSet<String>,
        never_creates: bool,
        precondition: Option<WritePrecondition>,
        origin: CreateOrigin,
        pending: u64,
        check_only: bool,
    ) -> std::result::Result<bool, InvokeError> {
        self.write_object_props_row(
            object_path,
            principal,
            incoming,
            removals,
            never_creates,
            precondition,
            origin,
            pending,
            check_only,
            false,
            None,
        )
        .map(|(was_created, _)| was_created)
    }

    /// [`Self::write_object_props_mode`] that also returns the row stored under the lock.
    #[allow(clippy::too_many_arguments)]
    fn write_object_props_row(
        &self,
        object_path: &str,
        principal: &Principal,
        incoming: crate::store::Attrs,
        removals: &BTreeSet<String>,
        never_creates: bool,
        precondition: Option<WritePrecondition>,
        origin: CreateOrigin,
        pending: u64,
        check_only: bool,
        host_row: bool,
        since: Option<&crate::registry::TrailMark>,
    ) -> std::result::Result<(bool, Option<crate::store::Attrs>), InvokeError> {
        // #863: a property name holding U+0000 (a write or a removal) is refused before anything else.
        if incoming.keys().chain(removals.iter()).any(|k| k.contains('\0')) {
            return Err(InvokeError::Refused {
                code: "invalid-input".into(),
                detail: "a property name contains U+0000, which is not allowed".into(),
            });
        }
        if incoming.keys().chain(removals.iter()).any(|k| k == crate::canonical_json::RAW_VALUE_KEY) {
            return Err(InvokeError::Refused {
                code: "invalid-input".into(),
                detail: format!("the property name \"{}\" is reserved", crate::canonical_json::RAW_VALUE_KEY),
            });
        }
        // ADR-0136 D2/D6: every writer's values pass the number rule here, and a `$` member stays a string.
        let incoming = incoming
            .into_iter()
            .map(|(k, v)| {
                if k.starts_with('$') && !v.is_string() {
                    return Err(InvokeError::Refused {
                        code: "invalid-input".into(),
                        detail: format!("'{k}' must be a string"),
                    });
                }
                // Every writer meets the data plane's `$policy` rule, so none stores one that cannot be evaluated.
                let v = match (k.as_str(), v.as_str()) {
                    ("$policy", Some(t)) => crate::write_rules::canonical_policy_text(t, self.policy_inheritance)
                        .map_err(InvokeError::BadRequest)?
                        .into(),
                    _ => v,
                };
                crate::canonical_json::normalize_value(v)
                    .map(|v| (k, v))
                    .map_err(|e| InvokeError::Refused { code: "invalid-input".into(), detail: e.to_string() })
            })
            .collect::<std::result::Result<crate::store::Attrs, _>>()?;
        // Precondition (enforced by both callers — `object_put` and `object_set_at`):
        // the path is a client-addressable object, never an internal `@shared/<def>`
        // / `$`-reserved key. Asserted here so a future caller can't bypass the C1
        // guard and forge component-private state through this shared core.
        debug_assert!(is_addressable_object_path(object_path), "write_object_props: unaddressable path");
        // The write-authorization core lives in `check_object_write` (shared with
        // the atomic-invocation buffered/commit paths, ADR-0046).
        // Was-created (ADR-0035): true iff the object had NO stored data before this
        // write — the same notion of existence the object listing (`GET /act`) uses, so
        // a `PUT` to an object that already exists (however it was first written —
        // data-plane PUT, `object.set-at`, OR the buffered `object.set`, which stamps
        // `$owner` only when it creates) is correctly an `onChange`, not an `onCreate`. Decided
        // UNDER the write lock that serializes the write, so the classification can't
        // race a concurrent first PUT (a pre-read outside the lock could mis-fire
        // `onCreate` twice).
        let mut was_created = false;
        let mut row = None;
        let actor = crate::delegation::request_actor();
        // The whole reload→validate→merge→persist runs under the object's write lock
        // (ADR-0050: a per-process mutex today, a cross-node `pg_advisory_lock` on the
        // PostgreSQL backend — so two nodes incrementing one object can't lose an
        // update). A reload error must NOT default to empty — the write-back would
        // then erase every other key on the object (review H1 / M-int1) — so it fails.
        let answer = || {
            self.hidden_json_answer(
                object_path,
                principal,
                &incoming,
                removals,
                precondition.as_ref(),
                origin,
                pending,
                check_only,
            )
        };
        self.with_hidden_answer(object_path, &answer, &mut |hold, met| {
            (was_created, row) = self.write_object_props_held(
                object_path,
                principal,
                &incoming,
                removals,
                never_creates,
                precondition.as_ref(),
                actor.as_deref(),
                origin,
                pending,
                check_only,
                host_row,
                since,
                hold,
                met,
            )?;
            if row.is_some() {
                publish_write_event(self, object_path, was_created, principal.subject.as_deref());
            }
            Ok(())
        })?;
        // The lock is released (with_governor_hold returned) BEFORE firing hooks: a hook may
        // write this same object via `object.set`/`set-at`, which re-acquires the
        // lock (a non-reentrant std mutex) — holding it across the synchronous hook
        // would self-deadlock.
        // Lifecycle hook (ADR-0035/0039), after the write persisted (the bus event is
        // already recorded under the lock, ADR-0156): fire any guest
        // `on<Event>` hook under registrant authority. Synchronous, fire-and-observe —
        // a hook failure is logged, never failing this write; a no-op when no hook is
        // deployed (the common case, incl. host-initiated seeding). The triggering
        // subject rides in the payload for information only.
        if row.is_some() {
            mark_object(object_path, true);
            fire_write_hook(self, object_path, was_created, principal);
        }
        Ok((was_created, row))
    }

    /// What a JSON write presents at an absent path: a secrets-mount object is born with its own `$policy`
    /// whatever the body, so a refusal for a stored object the caller may not read is decided against that
    /// same presentation.
    fn presented_at_empty_path(
        &self,
        object_path: &str,
        incoming: &crate::store::Attrs,
        removals: &BTreeSet<String>,
    ) -> crate::store::Attrs {
        let mut members = with_removals(incoming, removals, true);
        if !members.contains_key("$policy") && self.is_secret_mount_path(object_path) {
            members.insert("$policy".to_string(), serde_json::Value::from(crate::secrets::birth_policy_json()));
        }
        members
    }

    /// The JSON write's [`Self::hidden_answer`]. It takes no stored row, so it cannot tell one from another.
    #[allow(clippy::too_many_arguments)]
    fn hidden_json_answer(
        &self,
        object_path: &str,
        principal: &Principal,
        incoming: &crate::store::Attrs,
        removals: &BTreeSet<String>,
        precondition: Option<&WritePrecondition>,
        origin: CreateOrigin,
        pending: u64,
        check_only: bool,
    ) -> InvokeError {
        let members = self.presented_at_empty_path(object_path, incoming, removals);
        // What the same request's precondition answers at a path with nothing stored.
        let free_check = |empty: &crate::store::Attrs| match precondition {
            Some(pre) => self.check_write_precondition(object_path, principal, empty, pre),
            None => Ok(()),
        };
        let write = Creation {
            incoming: Some(&members),
            removals,
            pre: Some(&free_check),
            pending,
            no_subject: check_only,
            ..Creation::new(object_path, principal, origin, origin_site(origin))
        };
        self.hidden_answer(write, &BTreeMap::new())
    }

    /// The stateless refusals every binary write meets before any store access, shared by the
    /// data-plane PUT, the embedding API and the verbs' `set-bytes` / `set-bytes-at` (#227): an
    /// unaddressable path, a secrets-mount path, a control character in the type, a type that is
    /// not one ASCII media type, and a value over `RESTACT_MAX_BLOB_BYTES`. Returns the type to
    /// store (the empty type is `application/octet-stream`).
    pub(crate) fn check_blob_input(
        &self,
        path: &str,
        content_type: &str,
        len: usize,
    ) -> std::result::Result<String, InvokeError> {
        refuse_over_cap(path)?;
        if !is_addressable_object_path(path) {
            return Err(InvokeError::Forbidden("object path is empty or uses the reserved '@' namespace".into()));
        }
        // ADR-0087 R1: a binary value is never stored on a secrets-mount path, by any caller.
        if self.is_secret_mount_path(path) {
            return Err(InvokeError::BadRequest("a binary (non-JSON) PUT is refused on a secrets mount path".into()));
        }
        // ADR-0126 D3: the runners read a content type that starts with the host-error tag
        // as a refusal, so stored data must never be able to carry a control character.
        if content_type.chars().any(char::is_control) {
            return Err(InvokeError::Refused {
                code: "invalid-input".into(),
                detail: "content type contains a control character".into(),
            });
        }
        // restact#673: a type that is not exactly one media type (a comma list, no slash, inner
        // whitespace) could be read as a different type by a filter than by the host. The empty
        // type still defaults to application/octet-stream below.
        if !content_type.is_empty() && !crate::http_util::is_single_media_type(content_type) {
            return Err(InvokeError::Refused {
                code: "invalid-input".into(),
                detail: "content type is not a single media type".into(),
            });
        }
        // A type the response cannot carry (a non-ASCII parameter) would be stored, then served as
        // octet-stream with the type lost, so the write is refused instead.
        if !content_type.is_ascii() || axum::http::HeaderValue::from_str(content_type).is_err() {
            return Err(InvokeError::Refused {
                code: "invalid-input".into(),
                detail: "content type must be exactly one ASCII media type (type/subtype with optional parameters)"
                    .into(),
            });
        }
        let cap = crate::store::max_blob_bytes();
        if len > cap {
            return Err(InvokeError::TooLarge(format!("blob is {len} bytes; limit is {cap}")));
        }
        Ok(if content_type.is_empty() { "application/octet-stream".to_string() } else { content_type.to_string() })
    }

    /// The content-type rule of a VERB's binary write (#227): [`Self::check_blob_input`]'s, and
    /// no JSON-family type. The data plane can never store one (a JSON `Content-Type` routes to
    /// the property merge), so a verb-written `application/json` blob would be an object a client
    /// could no longer overwrite by PUT.
    pub(crate) fn check_verb_blob_type(content_type: &str) -> std::result::Result<(), InvokeError> {
        if crate::http_util::is_json_media_type(content_type) {
            return Err(InvokeError::Refused {
                code: "invalid-input".into(),
                detail: "a JSON content type is a property write, not a binary value".into(),
            });
        }
        Ok(())
    }

    /// The object-level decision of a binary write, made against `current` (the object as
    /// stored, or the invocation's snapshot of it): the governed-creation gate, the effective
    /// write policy with first-writer-owns (a caller who may not read the object is answered as
    /// at a free path), the request's preconditions, and the connector birth rule. The admission
    /// rules are the caller's. One core for the data-plane PUT, the embedding API and both verb
    /// paths (#227). `write` is judged where nothing is stored. `hidden` is given it as at a free path, and
    /// answers for a caller who may not read the object.
    pub(super) fn blob_write_gate(
        &self,
        current: &crate::store::Attrs,
        pre: Option<&crate::Preconditions>,
        write: Creation<'_, '_>,
        hidden: impl FnOnce(Creation<'_, '_>) -> InvokeError,
    ) -> std::result::Result<(Option<String>, Vec<String>), InvokeError> {
        self.blob_gate(current, pre, write, hidden, false)
    }

    /// [`Self::blob_write_gate`], which `remove-bytes` also meets (`removal`).
    fn blob_gate(
        &self,
        current: &crate::store::Attrs,
        pre: Option<&crate::Preconditions>,
        write: Creation<'_, '_>,
        hidden: impl FnOnce(Creation<'_, '_>) -> InvokeError,
        removal: bool,
    ) -> std::result::Result<(Option<String>, Vec<String>), InvokeError> {
        let (path, principal) = (write.path, write.principal);
        // What the same binary PUT's preconditions answer at a path with nothing stored.
        let http_pre = |empty: &crate::store::Attrs| match pre {
            Some(p) => self.check_http_preconditions(path, principal, empty, p),
            None => Ok(()),
        };
        if current.is_empty() {
            // Nothing is stored, so the list decides whether this caller may create here.
            let mut creation = Creation { pre: Some(&http_pre), ..write };
            self.admit(AUTHORITY, &mut creation)?;
            return Ok(creation.governors);
        }
        // Creation-admission for a governed tree (ADR-0062 rule 5, extended by
        // ADR-0085), for a stored object decided as a creation: the anchor's `write` policy
        // admits the writer. No-op for any other.
        let gated = |e: InvokeError| self.hidden_gate_refusal(path, current, principal, removal, e);
        let governors = self.creation_gate_anchor(path, current, principal, false, false).map_err(gated)?;
        // Object-level write gate on the EFFECTIVE policy (own, inherited, or default);
        // a write decided as a creation has had the creation gate above instead.
        // An unresolvable policy on any stored object is a store fault (503),
        // answered before any span so a fault records no allow or deny.
        let effective = self.write_policy(path, current, principal);
        effective.require_resolved().map_err(gated)?;
        // ADR-0100 D4: `restact.policy` — the binary write's object-level decision.
        if !decided_as_creation(current) {
            let policy_span = crate::telemetry::facade::policy_span();
            let _policy_entered = policy_span.enter();
            let allowed = effective.allows_write(principal);
            // A caller who may not READ the object is answered as at a free
            // path; a reader who may not write gets the 403.
            let unreadable = !allowed && !effective.allows_read(principal);
            drop(effective);
            if allowed {
                crate::telemetry::facade::record_policy_allow(&policy_span);
            } else {
                crate::telemetry::facade::record_policy_deny(
                    &policy_span,
                    crate::telemetry::facade::PolicyDenyReason::Policy,
                );
                if unreadable {
                    // As the same binary PUT is at a path with nothing stored, the policy walk included.
                    let no_members = BTreeMap::new();
                    return Err(hidden(Creation { incoming: Some(&no_members), pre: Some(&http_pre), ..write }));
                }
                return Err(InvokeError::Forbidden(format!("may not write '{path}'")));
            }
        }
        // `If-Match` / `If-None-Match` against the object's tag, after the two
        // authorization gates above (RFC 9110 13.2.1).
        if let Some(pre) = pre {
            self.check_http_preconditions(path, principal, current, pre)?;
        }
        Ok(governors)
    }

    /// The binary PUT's [`Self::hidden_answer`], as [`Self::blob_gate`] presents it. It takes no stored row, so it
    /// cannot tell one from another. `charge` is the write's length and the invocation's other bytes.
    #[allow(clippy::too_many_arguments)]
    fn hidden_blob_answer(
        &self,
        path: &str,
        principal: &Principal,
        own: &crate::store::Attrs,
        pre: Option<&crate::Preconditions>,
        origin: CreateOrigin,
        pending: u64,
        charge: (u64, InflightOf<'_>),
    ) -> InvokeError {
        let http_pre = |empty: &crate::store::Attrs| match pre {
            Some(p) => self.check_http_preconditions(path, principal, empty, p),
            None => Ok(()),
        };
        let nothing = BTreeMap::new();
        let (len, inflight) = charge;
        let write = Creation {
            incoming: Some(&nothing),
            pre: Some(&http_pre),
            pending,
            blob: Some(BlobCharge { current: &nothing, len, inflight }),
            ..Creation::new(path, principal, origin, "blob write")
        };
        self.hidden_answer(write, own)
    }

    /// The advisory storage check (ADR-0152 D4) for a binary write of `len` bytes over `current`: refuse
    /// when the row's owner after the write (the stored `$owner`, or the caller on a create; none for a
    /// legacy ownerless row) would hold more than the cap. `inflight` is the invocation tree's term.
    pub(crate) fn check_blob_storage(
        &self,
        path: &str,
        principal: &Principal,
        current: &crate::store::Attrs,
        len: u64,
        inflight: InflightOf<'_>,
    ) -> std::result::Result<(), InvokeError> {
        let Some(owner) = blob_row_owner(current, principal) else { return Ok(()) };
        let inf = inflight(&owner);
        // A path whose committed blob the tree already accounts (credited, or written by the tree) has base 0 (ADR-0152 D3).
        let base = if inf.staged { 0 } else { inf.row.unwrap_or_else(|| crate::store::row_charge(current)) };
        self.storage_over_cap(path, &owner, base, len, inf)
    }

    /// `held(o) + net + len - replaced + above > cap` is a `quota` refusal; free without a cap. `net` is the
    /// tree's `through - credit` (negative while it replaces committed bytes).
    fn storage_over_cap(
        &self,
        path: &str,
        owner: &str,
        replaced: u64,
        len: u64,
        inflight: Inflight,
    ) -> std::result::Result<(), InvokeError> {
        let Some(cap) = self.store.storage_cap() else { return Ok(()) };
        // A call whose rise is not positive is never refused (ADR-0152 D2/D3): an owner over the cap can
        // always delete, shrink or rewrite at the same size. Superseded bytes are in `net`, so a
        // second rewrite of a staged path is a rise.
        let rise = inflight.net + i128::from(len) - i128::from(replaced);
        if rise <= 0 {
            return Ok(());
        }
        let held = self.store.owner_stored_bytes(owner).map_err(|e| store_fault(path, "read", &e))?;
        if i128::from(held) + rise + inflight.above > i128::from(cap) {
            return Err(InvokeError::Quota(crate::quota::QuotaHit::storage()));
        }
        Ok(())
    }

    /// Store `bytes` as the BINARY representation of object `path` (ADR-0053):
    /// the bytes go to the content-addressed blob store (dedup'd), and the object's
    /// attrs hold a small reference (`$blob`/`$blob-type`/`$blob-size`) — so the per-
    /// object size cap and whole-map rewrite count the tiny reference, not the
    /// media. Gated by the object-level write policy (first-writer-owns / `$policy.write`)
    /// under the object's write lock. Size-capped by `RESTACT_MAX_BLOB_BYTES`. Returns
    /// whether the object was newly created.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn object_put_blob(
        &self,
        path: &str,
        principal: &Principal,
        content_type: &str,
        bytes: Vec<u8>,
        pre: Option<crate::Preconditions>,
        origin: CreateOrigin,
    ) -> std::result::Result<bool, InvokeError> {
        self.object_put_blob_pending(path, principal, content_type, bytes, pre, origin, 0, &no_inflight)
    }

    /// [`Self::object_put_blob`] for a verb frame's `set-bytes-at`: `pending` is the invocation's other
    /// creations the owner's count has not seen.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn object_put_blob_pending(
        &self,
        path: &str,
        principal: &Principal,
        content_type: &str,
        bytes: Vec<u8>,
        pre: Option<crate::Preconditions>,
        origin: CreateOrigin,
        pending: u64,
        inflight: InflightOf<'_>,
    ) -> std::result::Result<bool, InvokeError> {
        let ct = self.check_blob_input(path, content_type, bytes.len())?;
        // The reserved delegation paths refuse every write route, whether or not the object exists.
        self.write_path_refusal(path, &BTreeMap::new())?;
        let caller = principal.label().to_string();
        let sha = crate::store::sha256_hex(&bytes);
        let mut created = false;
        let mut row = RowCharge::default();
        let actor = crate::delegation::request_actor();
        let pin = crate::store::BlobPin::new_tree();
        let answer = || {
            let mut own = BTreeMap::new();
            insert_blob_ref(&mut own, &sha, &ct, bytes.len());
            let charge = (bytes.len() as u64, inflight);
            self.hidden_blob_answer(path, principal, &own, pre.as_ref(), origin, pending, charge)
        };
        let written = self.with_hidden_answer(path, &answer, &mut |hold, met| {
            let attrs = self.store.get_attrs(path).map_err(|e| store_fault(path, "read", &e))?;
            created = attrs.is_empty();
            let len = bytes.len() as u64;
            let write = || Creation {
                creates: created,
                pending,
                blob: Some(BlobCharge { current: &attrs, len, inflight }),
                ..Creation::new(path, principal, origin, "blob write")
            };
            let (anchor, missing) = self.blob_write_gate(&attrs, pre.as_ref(), write(), |_| met.refuse())?;
            // ADR-0111 D1 / restact#254 F1: ownership is recorded on CREATE only; a blob
            // PUT onto an existing ownerless object never records its writer.
            let mut after = attrs.clone();
            insert_blob_ref(&mut after, &sha, &ct, bytes.len());
            if created {
                after.entry("$owner".to_string()).or_insert(caller.clone().into());
            }
            // A binary write carries no `$policy`, so a create falls under what is above it (ADR-0209).
            let mut hold_rule = || {
                if !created {
                    return Ok(true);
                }
                let governor = match anchor.clone() {
                    None => self.exposing_folder(path, open_to_all(&after))?,
                    anchor => anchor,
                };
                hold.admit(path, governor.as_deref(), &missing, false, principal)
            };
            // Before the bytes are stored, so a refused write leaves none behind.
            let sized = Some(SizedRow { base: &after, extra: None, stamps_owner: false });
            if let Admitted::RunAgain =
                self.admit(ADMISSION, &mut Creation { sized, hold: Some(&mut hold_rule), ..write() })?
            {
                return Ok(());
            }
            self.store.put_data_blob(&sha, &bytes, &pin).map_err(|e| store_fault(path, "write", &e))?;
            // ADR-0109 D10: a blob write is a committed mutation (provenance; the
            // lifecycle reaction runs after the lock), stamped into the map written below.
            crate::provenance::stamp(&mut after, principal.subject.as_deref(), actor.as_deref(), created);
            self.store.put_attrs(path, &after).map_err(|e| store_fault(path, "write", &e))?;
            row = row_cost(&after);
            // Recorded inside the lock so a racing delete's boundary cannot precede it (ADR-0156 D2).
            publish_write_event(self, path, created, principal.subject.as_deref());
            Ok(())
        });
        // The call-local pin ends with the call, committed or refused: a refused write reclaims its bytes.
        if let Err(e) = self.store.release_blob_pins(&pin.scope, Some(&pin.tree)) {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE,
                "blob pin release failed for {path}: {e}"
            );
        }
        written?;
        mark_object(path, true);
        mark_blob(self, path, row, None);
        // After the lock and pin are released, as for a JSON write (ADR-0157): a hook may re-enter
        // the object's lock.
        fire_write_hook(self, path, created, principal);
        Ok(created)
    }

    /// The authority `remove-bytes` needs: a binary write's gate. A caller who may not read the object is told
    /// `not-found` whatever the gate would add for a free path (a creation rule, a count), so an existing object and
    /// an absent one answer alike.
    pub(crate) fn remove_blob_gate(
        &self,
        path: &str,
        principal: &Principal,
        current: &crate::store::Attrs,
        inflight: InflightOf<'_>,
    ) -> std::result::Result<(), InvokeError> {
        let policy = self.write_policy(path, current, principal);
        if !current.is_empty() {
            policy.require_resolved()?;
            // Neither reader nor writer is told `not-found` before the gate does any work a free path would show.
            if !policy.allows_write(principal) && !policy.allows_read(principal) {
                return Err(remove_bytes_absent_object());
            }
        }
        let write = Creation {
            blob: Some(BlobCharge { current, len: 0, inflight }),
            ..Creation::new(path, principal, CreateOrigin::VerbFrame, "verb remove-bytes")
        };
        // A removal creates nothing, so there is no free path to answer from.
        match self.blob_gate(current, None, write, |_| remove_bytes_absent_object(), true) {
            Err(e @ (InvokeError::Unavailable(_) | InvokeError::Timeout)) => Err(e),
            Err(e) if current.is_empty() || policy.allows_read(principal) => Err(e),
            Err(_) => Err(remove_bytes_absent_object()),
            // The gate's anchor and parents are unused: a removal creates nothing, so it holds none (ADR-0209).
            Ok(_) => Ok(()),
        }
    }

    /// `object.remove-bytes-at` at the default consistency level: take the binary value off a FOREIGN object under
    /// its lock, as `object_put_blob_pending` puts one on. `Ok(false)` is the no-op (nothing stored, nothing
    /// written). The `onChange` hook fires after the lock is released.
    pub(crate) fn object_remove_blob(
        &self,
        path: &str,
        principal: &Principal,
    ) -> std::result::Result<bool, InvokeError> {
        refuse_over_cap(path)?;
        if !is_addressable_object_path(path) {
            return Err(InvokeError::Forbidden("object path is empty or uses the reserved '@' namespace".into()));
        }
        self.write_path_refusal(path, &BTreeMap::new())?;
        let actor = crate::delegation::request_actor();
        let mut removed = false;
        self.coordinator.with_locks(&[path], &mut || {
            let mut attrs = self.store.get_attrs(path).map_err(|e| store_fault(path, "read", &e))?;
            if attrs.is_empty() {
                return Err(remove_bytes_absent_object());
            }
            self.remove_blob_gate(path, principal, &attrs, &no_inflight)?;
            if remove_bytes_is_noop(&attrs) {
                return Ok(());
            }
            drop_blob_ref(&mut attrs);
            crate::provenance::stamp(&mut attrs, principal.subject.as_deref(), actor.as_deref(), false);
            self.store.put_attrs(path, &attrs).map_err(|e| store_fault(path, "write", &e))?;
            removed = true;
            // Recorded inside the lock so a racing delete's boundary cannot precede it (ADR-0156 D2).
            if remove_bytes_announces(removed) {
                publish_write_event(self, path, false, principal.subject.as_deref());
            }
            Ok(())
        })?;
        if removed {
            mark_blob(self, path, RowCharge::default(), None);
        }
        // After the lock is released: a hook may re-enter the object's lock (ADR-0157).
        if remove_bytes_announces(removed) {
            fire_write_hook(self, path, false, principal);
        }
        Ok(removed)
    }

    /// Read object `path`'s BINARY representation (the `$blob` reference resolved to `(content_type, bytes)`),
    /// gated by the object-level read policy against `principal`. Its callers are the native
    /// `get_bytes` (ADR-0053) and `RouteExecutor::object_get_blob`; the data-plane binary GET reads
    /// through `object_get_repr`. `Err` is a store fault (`Unavailable`, 503) or a
    /// dangling or corrupt `$blob` reference (`Internal`, 500); absent and unreadable are `Ok(None)`.
    pub(crate) fn object_get_blob_checked(
        &self,
        path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<(String, Vec<u8>)>, InvokeError> {
        match self.object_get_blob_capped(path, principal, usize::MAX) {
            Ok(v) => Ok(v),
            Err(BlobReadError::Fault(e)) => Err(e),
            // `usize::MAX` is never exceeded.
            Err(BlobReadError::OverCap) => Ok(None),
        }
    }

    /// `object_get_blob_checked` with a size cap (ADR-0126 D2). The order is the uncapped read's:
    /// addressable path, record the read, attrs, absent, read gate, `$blob`; only then the
    /// size, so a refusal is no existence or size oracle. `BlobReadError::OverCap` means the value
    /// is over `cap`: `$blob-size` is checked before the blob is read, the real length after (a
    /// missing or understated `$blob-size`), and the bytes are dropped. A store error is
    /// `BlobReadError::Fault` (503 for I/O, 500 for a dangling or corrupt ref, restact#999); only
    /// errors differ from before, so each authorization decision above is unchanged.
    pub(crate) fn object_get_blob_capped(
        &self,
        path: &str,
        principal: &Principal,
        cap: usize,
    ) -> std::result::Result<Option<(String, Vec<u8>)>, BlobReadError> {
        self.registry.judged(|| -> std::result::Result<_, BlobReadError> {
            if !is_addressable_object_path(path) {
                return Ok(None);
            }
            // ADR-0083 half 1: `get-bytes`/`get-bytes-at` are `object`-capability reads of
            // `path` — recorded regardless of outcome below (absent, non-binary, or
            // read-denied), mirroring `object_get_at_in`: a view that reads "is there a
            // blob here?" depends on `path` even when today's answer is no.
            observe_read(path);
            let load = || self.store.get_attrs(path).map_err(|e| BlobReadError::Fault(store_fault(path, "read", &e)));
            let mut attrs = load()?;
            // ADR-0151 D4: a miss is a dangling reference only when the attributes still name the same blob.
            // Otherwise an overwrite and a reclaim ran between the attribute read and the blob read, so the
            // read starts over on the fresh attributes, gate included. A bounded retry, then 503.
            for _ in 0..BLOB_READ_ATTEMPTS {
                let sha = match self.object_get_blob_step(path, principal, &attrs, cap)? {
                    BlobStep::Done(v) => return Ok(v),
                    BlobStep::Missing(sha) => sha,
                };
                let fresh = load()?;
                if fresh.str_of("$blob") == Some(sha.as_str()) {
                    return Err(BlobReadError::Fault(blob_integrity_fault(path, &sha, None)));
                }
                attrs = fresh;
            }
            Err(BlobReadError::Fault(InvokeError::Unavailable(
                "the object changed while it was being read; retry".to_string(),
            )))
        })?
    }

    /// [`Self::object_get_blob_capped_in`] for a read of `path` through an invocation's buffered
    /// view of it (read-your-writes, #227); the read is recorded as the store read is.
    pub(crate) fn object_get_blob_overlay(
        &self,
        path: &str,
        principal: &Principal,
        attrs: &crate::store::Attrs,
        cap: usize,
    ) -> std::result::Result<Option<(String, Vec<u8>)>, BlobReadError> {
        if !is_addressable_object_path(path) {
            return Ok(None);
        }
        observe_read(path);
        self.object_get_blob_capped_in(path, principal, attrs, cap)
    }

    /// [`Self::object_get_blob_capped`] over `attrs` the caller already holds: the stored attrs,
    /// or an invocation's buffered view of them (read-your-writes, #227). Everything after the
    /// load is the same gate and the same cap.
    pub(crate) fn object_get_blob_capped_in(
        &self,
        path: &str,
        principal: &Principal,
        attrs: &crate::store::Attrs,
        cap: usize,
    ) -> std::result::Result<Option<(String, Vec<u8>)>, BlobReadError> {
        // Caller-held attrs are an invocation's own staged view, and this tree pins the blob it staged, so
        // a miss is not a reclaim race and is not re-resolved. It can only be a pin that expired
        // (PostgreSQL retention) and a reclaim after it: retryable, so 503 rather than the damaged-value 500.
        match self.object_get_blob_step(path, principal, attrs, cap)? {
            BlobStep::Done(v) => Ok(v),
            BlobStep::Missing(sha) => {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_STORE,
                    "staged blob {sha} of '{}' was reclaimed before it was read back (an expired pin on PostgreSQL, else damage)",
                    crate::egress::escape_field(path)
                );
                Err(BlobReadError::Fault(InvokeError::Unavailable(
                    "the binary value was reclaimed before it could be read back; retry".to_string(),
                )))
            }
        }
    }

    /// One read over `attrs`: the gate, the cap, then the blob. `Missing` is the store holding no bytes
    /// for the `$blob` named, left to the caller to classify (race or damage).
    fn object_get_blob_step(
        &self,
        path: &str,
        principal: &Principal,
        attrs: &crate::store::Attrs,
        cap: usize,
    ) -> std::result::Result<BlobStep, BlobReadError> {
        if attrs.is_empty() {
            return Ok(BlobStep::Done(None));
        }
        // Object-level read gate: own `$policy.read`, else a governing anchor's,
        // else default (ADR-0062). Backs the binary GET + native `get_bytes`.
        match self.object_read_allowed_checked(path, attrs, principal) {
            Ok(true) => {}
            Ok(false) => {
                // A denial caused by a malformed governing policy (which persists, so this re-check is
                // stable) is a fault, as on the data plane (`object_get_repr`); a resolved denial is no value.
                if matches!(self.effective_object_policy(path, attrs).source, PolicySource::Unresolvable) {
                    return Err(BlobReadError::Fault(InvokeError::Unavailable(
                        "the governing policy could not be resolved".to_string(),
                    )));
                }
                return Ok(BlobStep::Done(None));
            }
            Err(e) => return Err(BlobReadError::Fault(e)),
        }
        // A secrets-mount slot never serves binary content, whatever it stored before the mount.
        if self.is_secret_mount_path(path) {
            return Ok(BlobStep::Done(None));
        }
        let Some(sha) = attrs.str_of("$blob") else { return Ok(BlobStep::Done(None)) };
        let ct = attrs.str_of("$blob-type").map(String::from).unwrap_or_else(|| "application/octet-stream".to_string());
        if let Some(size) = attrs.str_of("$blob-size").and_then(|s| s.parse::<usize>().ok()) {
            if size > cap {
                return Err(BlobReadError::OverCap);
            }
        }
        // The store bounds the read by the caller's cap and by the class ceiling, whichever is lower. A stored
        // blob over the ceiling is damage (the caller's cap does not apply); one between the cap and the ceiling
        // is the caller's own over-cap refusal.
        let ceiling = crate::store::BlobClass::Data.ceiling();
        let max = (cap as u64).min(ceiling);
        let bytes = match self.store.get_blob_bounded(sha, max) {
            Ok(crate::store::BlobRead::Found(b)) => b,
            Ok(crate::store::BlobRead::Missing) => return Ok(BlobStep::Missing(sha.to_string())),
            Ok(crate::store::BlobRead::TooLarge { len }) if len <= ceiling => return Err(BlobReadError::OverCap),
            Ok(crate::store::BlobRead::TooLarge { len }) => {
                let e = crate::store::blob_oversize_error(sha, crate::store::BlobClass::Data, len);
                return Err(BlobReadError::Fault(blob_integrity_fault(path, sha, Some(&e))));
            }
            Err(e) if crate::store::is_blob_integrity_fault(&e) => {
                return Err(BlobReadError::Fault(blob_integrity_fault(path, sha, Some(&e))))
            }
            Err(e) => return Err(BlobReadError::Fault(store_fault(path, "read", &e))),
        };
        Ok(BlobStep::Done(Some((ct, bytes))))
    }

    /// ADR-0109 D10: the provenance record of an object, or `None` when it is absent or
    /// `principal` fails the object-level read gate (`object_read_allowed_checked`: the object's
    /// own `$policy.read`, or the governing anchor's under ADR-0062) -- the very first
    /// test a `GET` applies, so a denial and an absent object are indistinguishable.
    /// A per-property ACL that hides every VALUE does not hide the record, as on a `GET`
    /// (which answers `200` there too).
    pub(crate) fn object_provenance(
        &self,
        path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<serde_json::Value>, InvokeError> {
        self.registry.judged(|| -> std::result::Result<_, InvokeError> {
            if !is_addressable_object_path(path) {
                return Ok(None);
            }
            let attrs = self.store.get_attrs(path).map_err(|e| store_fault(path, "read", &e))?;
            // Existence and the object-level read gate, the very test a JSON or a
            // binary GET of this object applies first: a stranger gets what a GET
            // gets, and the facet is no existence or authorization oracle.
            if attrs.is_empty() || !self.object_read_allowed_checked(path, &attrs, principal)? {
                return Ok(None);
            }
            Ok(Some(crate::provenance::body(&attrs)))
        })?
    }

    /// A caller's own object-level access to `path` (`GET /act/<obj>?meta=access`, ADR-0201): `None` is the
    /// `GET`'s refusal. Every member is the decision its enforcing path takes, judged on one ancestor snapshot;
    /// only the read gate records a policy outcome, so an advisory deny is no refusal in the metrics.
    pub(crate) fn object_access(
        &self,
        path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<crate::executors::ObjectAccess>, InvokeError> {
        self.registry.judged(|| -> std::result::Result<_, InvokeError> {
            if !is_addressable_object_path(path) {
                return Ok(None);
            }
            // One walk of the anchors serves the read gate, the creation gate and `may_set_policy`.
            let _memo = AncestorMemoScope::open_governance();
            let attrs = self.store.get_attrs(path).map_err(|e| store_fault(path, "read", &e))?;
            if attrs.is_empty() {
                return Ok(None);
            }
            let (readable, eff) = self.object_read_gate(path, &attrs, principal)?;
            if !readable {
                return if eff.lists(principal) == Some(true) { Err(list_only_refusal()) } else { Ok(None) };
            }
            // A write also meets the creation gate, for which a row with neither `$owner` nor `$policy` is
            // not yet created.
            let write = self.creation_admits(path, &attrs, principal, false)?
                && object_write_grant_unrecorded(&attrs, &eff, principal);
            // A `$policy` write meets the same gate, carrying its own policy, before `may_set_policy`.
            let manage =
                self.creation_admits(path, &attrs, principal, true)? && self.may_set_policy(path, &attrs, principal)?;
            // The 409 for stored descendants is no authority decision, so the facet leaves it out.
            let delete = eff.allows_delete(principal) && self.anchor_delete_authority(path, &attrs, principal)?;
            Ok(Some(crate::executors::ObjectAccess { read: true, write, delete, manage }))
        })?
    }

    /// Whether [`check_creation_gate`](Self::check_creation_gate) admits a write of `path`: an authorization refusal
    /// is `false`, and any other error (a store fault) is returned, so it never reads as a refusal.
    fn creation_admits(
        &self,
        path: &str,
        current: &crate::store::Attrs,
        principal: &Principal,
        incoming_has_policy: bool,
    ) -> std::result::Result<bool, InvokeError> {
        match self.check_creation_gate(path, current, principal, incoming_has_policy) {
            Ok(()) => Ok(true),
            Err(InvokeError::Forbidden(_) | InvokeError::NotFound) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Read a bare object's representation from one `get_attrs`, read again only when its blob was
    /// reclaimed under it (ADR-0151 D4); each pass is gated and tagged once (ADR-0148 D1/D6).
    pub(crate) fn object_get_repr(&self, path: &str, principal: &Principal) -> crate::executors::ObjectRepr {
        use crate::executors::ObjectRepr;
        self.registry
            .judged(|| {
                if !is_addressable_object_path(path) {
                    return ObjectRepr::Absent;
                }
                settle(&self.registry, |turn| {
                    // ADR-0100 D4: `restact.store.op` (`op="get"`) wraps ONLY the raw
                    // store read — scoped tightly so it exits BEFORE `object_read_allowed_checked`
                    // below mints its `restact.policy` span, keeping `restact.policy` a
                    // direct child of `restact.auth` (D4's tree), not nested under
                    // `restact.store.op`.
                    let mut attrs = {
                        let span = crate::telemetry::facade::store_op_span(self.store.backend_tag(), "get");
                        let _entered = span.enter();
                        let op_start = std::time::Instant::now();
                        let get_result = self.store.get_attrs(path);
                        crate::telemetry::facade::record_store_op_duration(
                            self.store.backend_tag(),
                            "get",
                            get_result.is_ok(),
                            op_start.elapsed().as_secs_f64(),
                        );
                        match get_result {
                            Ok(a) => a,
                            Err(e) => {
                                let _ = store_fault(path, "read", &e);
                                return ObjectRepr::Fault;
                            }
                        }
                    };
                    for _ in 0..BLOB_READ_ATTEMPTS {
                        if attrs.is_empty() {
                            return ObjectRepr::Absent;
                        }
                        // One read gate and one tag for both kinds (ADR-0148 D1/D6), taken on THIS pass's attrs so
                        // a re-resolved read tags the value it serves. A mount slot answers as one with no blob.
                        let stored = Stored::whole(Cow::Borrowed(&attrs));
                        let members = self
                            .read_members(path, stored, principal, Keep::Bounded, Projection::All, Some(turn))
                            .map_err(InvokeError::from);
                        // `settle` drops this answer and reads again.
                        if turn.changed() {
                            return ObjectRepr::Absent;
                        }
                        let (readable, etag) = match members {
                            Ok(Members::Readable { attrs: readable, .. }) => self.tagged(path, &attrs, readable),
                            // restact#205: a denial caused by an unresolvable governing policy (store
                            // fault on an ancestor, malformed record) is a server fault, not "absent".
                            Ok(Members::Denied { unresolvable: true, .. }) => return ObjectRepr::Fault,
                            Ok(Members::Denied { listed: true, .. }) => return ObjectRepr::Refused(list_only_refusal()),
                            Ok(Members::Denied { .. }) => return ObjectRepr::Absent,
                            Err(e @ InvokeError::Refused { .. }) => return ObjectRepr::Refused(e),
                            Err(_) => return ObjectRepr::Fault,
                        };
                        if !self.serves_blob(path, &attrs) {
                            return ObjectRepr::Json(readable, etag);
                        }
                        let Some(sha) = attrs.str_of("$blob") else {
                            return ObjectRepr::Absent;
                        };
                        let content_type = attrs
                            .str_of("$blob-type")
                            .map(String::from)
                            .unwrap_or_else(|| "application/octet-stream".to_string());
                        return match crate::store::read_blob(&*self.store, sha, crate::store::BlobClass::Data) {
                            Ok(Some(bytes)) => ObjectRepr::Binary { content_type, bytes, etag },
                            // A miss with changed attributes is an overwrite and a reclaim that ran after the
                            // attribute read: start over on the fresh ones, so the bytes, type and ETag agree
                            // (ADR-0151 D4). Unchanged attributes are a ref the store cannot serve: a fault, never
                            // "absent" (restact#999).
                            Ok(None) => {
                                let fresh = match self.store.get_attrs(path) {
                                    Ok(a) => a,
                                    Err(e) => {
                                        let _ = store_fault(path, "read", &e);
                                        return ObjectRepr::Fault;
                                    }
                                };
                                if fresh.str_of("$blob") == Some(sha) {
                                    let _ = blob_integrity_fault(path, sha, None);
                                    return ObjectRepr::Integrity;
                                }
                                attrs = fresh;
                                continue;
                            }
                            Err(e) if crate::store::is_blob_integrity_fault(&e) => {
                                let _ = blob_integrity_fault(path, sha, Some(&e));
                                ObjectRepr::Integrity
                            }
                            Err(e) => {
                                let _ = store_fault(path, "read", &e);
                                ObjectRepr::Fault
                            }
                        };
                    }
                    let _ =
                        store_fault(path, "read", &std::io::Error::other("the object changed while it was being read"));
                    ObjectRepr::Fault
                })
                .unwrap_or_else(|| ObjectRepr::Refused(redeclared()))
            })
            .unwrap_or_else(|why| ObjectRepr::Refused(why.into()))
    }

    /// [`object_shape_checked_until`](Self::object_shape_checked_until) with no wall deadline.
    /// Test fixtures only; the capability always passes its frame's deadline.
    #[cfg(test)]
    pub(crate) fn object_shape_checked(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<ObjShape, InvokeError> {
        self.object_shape_checked_until(object_path, principal, None)
    }

    /// The shape of `object_path` for the `object.shape`/`shape-at` capability
    /// (ADR-0033): readable property names + readable direct children + invokable
    /// verb names, all evaluated against the runs-as-caller `principal`.
    ///
    /// Cost: pages of `Store::object_children` of at most 256 children each, plus one record read per examined
    /// child, at most `MAX_SHAPE_CHILDREN` of them, never a scan of the store. A host call is not
    /// interrupted by the epoch, so `deadline` (the frame's armed wall deadline) is checked before every
    /// store operation and `Err(Timeout)` ends the call, the same outcome as any other overrun.
    ///
    /// `Err` is a store fault on the object's own record or a child's (`Unavailable`, 503), never
    /// an empty or short shape; absent and read-denied stay empty.
    pub(crate) fn object_shape_checked_until(
        &self,
        object_path: &str,
        principal: &Principal,
        deadline: Option<std::time::Instant>,
    ) -> std::result::Result<ObjShape, InvokeError> {
        self.object_shape_bounded(object_path, principal, deadline, &ReadLimits::default())
    }

    /// [`object_shape_checked_until`](Self::object_shape_checked_until) under `limits`.
    pub(crate) fn object_shape_bounded(
        &self,
        object_path: &str,
        principal: &Principal,
        deadline: Option<std::time::Instant>,
        limits: &ReadLimits,
    ) -> std::result::Result<ObjShape, InvokeError> {
        // ADR-0083 half 1: `shape`/`shape-at` (both funnel here) read `object_path`.
        observe_read(object_path);
        wall_check(deadline)?;
        let properties = if is_addressable_object_path(object_path) {
            let found = settle_read(&self.registry, |turn| {
                let attrs = self.store.get_attrs(object_path).map_err(|e| store_fault(object_path, "read", &e))?;
                wall_check(deadline)?;
                let stored = Stored::whole(Cow::Owned(attrs));
                let keep = Keep::Unbounded;
                Ok(self.read_members(object_path, stored, principal, keep, Projection::Names, Some(turn))?.readable())
            })?;
            found
                .map(|(m, holders)| {
                    // restact#449: the listed names include inherited members.
                    holders.iter().for_each(|h| observe_read(h));
                    m.into_keys().collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        // Direct children: an addressable object path exactly one segment deeper,
        // included on the SAME rule as `GET /act` (ADR-0028, so shape's children ⊆
        // what the collection listing would show — no extra existence oracle): a
        // child with ≥1 caller-readable property is listed; one with no readable
        // property only to its owner; a read-denied object (read_object → None)
        // never.
        //
        // The first MAX_SHAPE_CHILDREN addressable children in path order are examined; a truncated
        // result is acceptable (shape is advisory enumeration). Pages never exceed what the current
        // chunk still needs, so a chunk is always 256 consecutive examined children.
        let mut children: Vec<String> = Vec::new();
        let mut chunk: Vec<String> = Vec::with_capacity(SHAPE_CHUNK);
        let mut examined = 0usize;
        let mut after: Option<String> = None;
        loop {
            wall_check(deadline)?;
            let want = (SHAPE_CHUNK - chunk.len()).min(MAX_SHAPE_CHILDREN - examined);
            let (keys, resume) = self
                .store
                .object_children(object_path, after.as_deref(), want)
                .map_err(|e| store_fault(object_path, "read", &e))?;
            for k in keys {
                if examined < MAX_SHAPE_CHILDREN && is_addressable_object_path(&k) {
                    chunk.push(k);
                    examined += 1;
                }
            }
            let done = resume.is_none() || examined >= MAX_SHAPE_CHILDREN;
            if chunk.len() >= SHAPE_CHUNK || done {
                self.shape_chunk(object_path, &chunk, principal, deadline, limits, &mut children)?;
                chunk.clear();
            }
            if done {
                break;
            }
            after = resume;
        }
        // ADR-0139 D4: only the verbs the frame's principal could list in discovery.
        // One store read per distinct `readers:` path for this call (fail closed as before).
        wall_check(deadline)?;
        let ctx_readers: &dyn crate::policy::ReadersResolver = self;
        let readers = crate::discovery::RequestReaders::new(ctx_readers);
        let verbs =
            self.registry.visible_resolvable_verbs(object_path, principal, &readers, self.trusted_authors.as_ref());
        Ok(ObjShape { properties, children, verbs })
    }

    /// Loads one chunk of the children of `object_path`, up to `limits.shape_chunk` bytes at a time, and walks
    /// their ancestors under one memo, so siblings share ancestor reads and every ancestor read follows the load
    /// of the children it judges.
    fn shape_chunk(
        &self,
        object_path: &str,
        chunk: &[String],
        principal: &Principal,
        deadline: Option<std::time::Instant>,
        limits: &ReadLimits,
        children: &mut Vec<String>,
    ) -> std::result::Result<(), InvokeError> {
        let _memo = AncestorMemoScope::open();
        ancestor_memo_bound(limits.memo);
        let mut names = BTreeSet::new();
        let want = Projection::Names.want(&mut names, principal.subject.as_deref());
        let mut rest = chunk;
        let load = |paths: &[String]| {
            self.load_prefix(paths, want, limits.shape_chunk, deadline).map_err(|e| {
                // A load the deadline cut short is a timeout, not a store fault.
                wall_check(deadline).err().unwrap_or_else(|| store_fault(object_path, "read", &e))
            })
        };
        while !rest.is_empty() {
            wall_check(deadline)?;
            let batch = Turn::new(&self.registry);
            let (covered, rows, _held) = load(rest)?;
            rest = &rest[covered..];
            for mut row in rows {
                wall_check(deadline)?;
                let path = std::mem::take(&mut row.path);
                let mut loaded = Some(row);
                // The holders of a child that is listed. Only this child is loaded again.
                let listed = settle_from(batch.again(), |turn| -> std::result::Result<_, InvokeError> {
                    let mut row = match loaded.take() {
                        Some(row) => row,
                        None => {
                            wall_check(deadline)?;
                            let Some(row) = load(std::slice::from_ref(&path))?.1.pop() else { return Ok(None) };
                            row
                        }
                    };
                    let owner_is_caller = row.attrs.str_of("$owner") == Some(principal.label());
                    let stored = Stored::of(row.attrs.take_or_borrow(), &row.left_out, want);
                    let keep = Keep::Unbounded;
                    let read = self.read_members(&path, stored, principal, keep, Projection::Names, Some(turn))?;
                    Ok(match read {
                        Members::Readable { holders, count, listed, .. }
                            if row_is_listed(listed, count, owner_is_caller) =>
                        {
                            Some(holders)
                        }
                        _ => None,
                    })
                })
                .unwrap_or_else(|| Err(redeclared()))?;
                if let Some(holders) = listed {
                    observe_read(&path);
                    // An inherited member can be all that lists the child.
                    holders.iter().for_each(|h| observe_read(h));
                    children.push(path);
                }
            }
        }
        Ok(())
    }

    /// [`object_shape_checked`](Self::object_shape_checked) read as lossy: a store fault is an
    /// empty shape. Test fixtures only; production calls
    /// [`object_shape_checked_until`](Self::object_shape_checked_until).
    #[cfg(test)]
    pub(crate) fn object_shape(&self, object_path: &str, principal: &Principal) -> ObjShape {
        self.object_shape_checked(object_path, principal).unwrap_or_else(|_| ObjShape {
            properties: Vec::new(),
            children: Vec::new(),
            verbs: Vec::new(),
        })
    }

    /// `object.get-at` (ADR-0033): read one property on a (possibly FOREIGN) object
    /// `path`, gated by the property's read ACL against the runs-as-caller
    /// `principal` and read from the right scope. The read CORE for the capability
    /// (`HostState::get_at` only adds the `effective.data` attenuation), symmetric
    /// with `object_set_at`, so the resolve/ACL/scope/inheritance logic is the
    /// single source of truth and unit-testable.
    ///
    /// Rejects the reserved `@`/`$` namespaces (a verb may not name an internal
    /// `@shared/<def>` key directly and read it ACL-free — review C1/C2). A declared
    /// `inherit` property the target does not store locally takes the nearest
    /// ancestor's value / default ONLY when the target object EXISTS (has its own
    /// stored data): inheritance enriches an existing object, it never reads a value
    /// off a FOREIGN phantom path that the data plane (`GET /act/<path>`) would 404
    /// (ADR-0031 existence semantics — no inheritance oracle past the existence gate).
    ///
    /// `Err` is a store fault on the target's record or the `@shared/<def>` record
    /// (`Unavailable`, 503), never "no value" (restact#1011); absent and not-readable are `Ok(None)`.
    ///
    /// The target is read from the store; an ancestor the frame holds a write for is read as `held` leaves it.
    /// `note` is [`object_get_at_in`](Self::object_get_at_in)'s.
    ///
    /// One attempt: the caller settles `turn`, and keeps what was noted only for the answer that counts.
    pub(super) fn object_get_at_noted(
        &self,
        path: &str,
        name: &str,
        principal: &Principal,
        held: Held<'_>,
        note: &mut dyn FnMut(&str, Option<&serde_json::Value>),
        turn: &Turn<'_>,
    ) -> std::result::Result<Option<serde_json::Value>, InvokeError> {
        if !may_be_bound(path) || is_reserved_property(name) {
            return Ok(None);
        }
        // The target's attrs are loaded BEFORE the ACL gate: a `prop:` matcher in
        // the property's ACL resolves against THIS concrete object's instance
        // attrs (ADR-0042) — also for a shared-scoped property, whose VALUE lives
        // elsewhere (that branch now costs one extra attrs read).
        let attrs = self.store.get_attrs(path).map_err(|e| store_fault(path, "read", &e))?;
        let found = self.object_get_at_in(path, name, principal, &attrs, false, held, note);
        turn.check_read(path, name);
        found
    }

    /// [`object_get_at_noted`](Self::object_get_at_noted) for a test that has no frame.
    #[cfg(test)]
    pub(super) fn object_get_at_checked(
        &self,
        path: &str,
        name: &str,
        principal: &Principal,
        held: Held<'_>,
    ) -> std::result::Result<Option<serde_json::Value>, InvokeError> {
        settle_read(&self.registry, |turn| self.object_get_at_noted(path, name, principal, held, &mut |_, _| (), turn))
    }

    /// [`object_get_at_checked`](Self::object_get_at_checked) read as lossy: a store fault is no
    /// value. Test fixtures only; every production caller uses the checked form.
    #[cfg(test)]
    pub(crate) fn object_get_at(&self, path: &str, name: &str, principal: &Principal) -> Option<serde_json::Value> {
        self.object_get_at_checked(path, name, principal, Held::NOTHING).ok().flatten()
    }

    /// `object_get_at` over a SUPPLIED attrs view: the store-loaded map (above)
    /// or, in atomic-invocation mode, the invocation's buffered snapshot of a
    /// foreign path it has written (read-your-writes, ADR-0046). The gates are
    /// identical; only where the values come from differs. `held` is the same
    /// for the ancestors an `inherit` member is looked for on. `note` gets the definition and the stored value
    /// (`None`: absent) of a `shared` name the principal may read, and nothing for a refused one.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn object_get_at_in(
        &self,
        path: &str,
        name: &str,
        principal: &Principal,
        attrs: &crate::store::Attrs,
        pending_create: bool,
        held: Held<'_>,
        note: &mut dyn FnMut(&str, Option<&serde_json::Value>),
    ) -> std::result::Result<Option<serde_json::Value>, InvokeError> {
        if !may_be_bound(path)
            || is_reserved_property(name)
            || crate::secrets::is_mount_value_member(self.secrets_mount_pattern.as_deref(), path, name)
        {
            return Ok(None);
        }
        // ADR-0083 half 1: `get-at` on a FOREIGN path (including the atomic-
        // invocation read-your-writes branch, which also funnels here) is an
        // `object`-capability read of `path` — recorded regardless of the ACL
        // outcome below, since the disclosure filter at emission time re-checks
        // against the REQUESTING principal, which may differ from `principal` here
        // under `runs_as=owner` (ADR-0044).
        observe_read(path);
        let creator = pending_create.then(|| principal.label());
        // What the object-level read gate judges; the property rules read `attrs`.
        let judged = as_created(attrs, creator);
        Ok(match self.registry.resolve_property(path, name) {
            Some(rule) => {
                let owner = acl_owner_of(attrs, creator);
                if let Some(home) = rule.shared_path() {
                    // `shared` state is single-valued component-private state on the
                    // DEFINITION object, not part of the concrete object's data; it is
                    // gated by its own per-property ACLs. restact#284 F2: a read
                    // THROUGH an object path also needs that object's own read
                    // grant — the ACLs only narrow, so they cannot be a way around a
                    // read-denied object. A secret reference shows no list but its own (ADR-0094 D4.1).
                    if crate::secrets::is_mount_list_member(self.secrets_mount_pattern.as_deref(), path, name) {
                        return Ok(None);
                    }
                    if !rule.admits_read(principal, &owner, attrs) {
                        return Ok(None);
                    }
                    if !self.object_read_allowed_checked(path, &judged, principal)? {
                        return Ok(None);
                    }
                    let key = format!("@shared/{home}");
                    let row = self.store.get_attrs(&key).map_err(|e| store_fault(&key, "read", &e))?;
                    note(home, row.get(name));
                    return Ok(row.get(name).cloned());
                }
                // An `inherit` property on an object that EXISTS (`!attrs.is_empty()` is the existence
                // gate): the nearest holder value the caller could read on the holder (ADR-0112 A1),
                // else the default gated here. The pass decides this object's gate on the same walk.
                if rule.inherits() && !attrs.is_empty() && !attrs.contains_key(name) {
                    let ask = Ask {
                        path,
                        principal,
                        held,
                        keep: Keep::Bounded,
                        project: Projection::All,
                        gate: Some(&*judged),
                        defaults: Some((attrs, &owner)),
                    };
                    let Pass::Admitted { members, .. } = self.inherit_pass(ask, &[&rule])? else {
                        return Ok(None);
                    };
                    return Ok(members.into_iter().next().map(|m| {
                        // restact#449: the read depends on the holder.
                        if let Some(holder) = &m.holder {
                            observe_read(holder);
                        }
                        m.value
                    }));
                }
                // Instance scope: gate on the object-level `$policy.read` (C1 — the
                // same whole-object baseline the data plane's `read_object` applies).
                if !self.object_read_allowed_checked(path, &judged, principal)? {
                    return Ok(None);
                }
                // The target's own value, gated by the rule in effect at THIS object.
                attrs.get(name).filter(|_| rule.admits_read(principal, &owner, attrs)).cloned()
            }
            // Undeclared → instance-scoped, public per-property read (same default as
            // `get`), but still gated by the object-level `$policy.read` (C1). A
            // phantom path stores nothing, so this is `None` — no inheritance for an
            // undeclared property, hence no existence oracle here either.
            None => {
                if !self.object_read_allowed_checked(path, &judged, principal)? {
                    return Ok(None);
                }
                attrs.get(name).cloned()
            }
        })
    }

    /// The one read a site preparation makes (ADR-0221 D6): with `caller`'s own permissions, of the value the object
    /// at `path` itself stores, and only where `owner` owns it. The store is read, not a tree's held writes, and the
    /// path joins no read set. Every refusal is the same `result-refused`, so none says which condition failed.
    pub(crate) fn site_read(
        &self,
        path: &str,
        member: &str,
        owner: &str,
        caller: &Principal,
    ) -> std::result::Result<serde_json::Value, InvokeError> {
        let refused = crate::site_checks::judge::refused;
        if !is_addressable_object_path(path) || is_reserved_property(member) {
            return Err(refused());
        }
        // Nothing at or below a secrets mount, whatever the member is named.
        use crate::secrets::{below_mount, mount_matches};
        if self.secrets_mount_pattern.as_deref().is_some_and(|m| mount_matches(m, path) || below_mount(m, path)) {
            return Err(refused());
        }
        // Owner, object policy and member access are all decided on this one record.
        self.registry.judged(|| -> std::result::Result<_, InvokeError> {
            settle_read(&self.registry, |turn| {
                let attrs = self.store.get_attrs(path).map_err(|e| store_fault(path, "read", &e))?;
                let stored = stored_owner(&attrs);
                let admitted = stored.as_deref() == Some(owner)
                    && self.object_read_allowed_checked(path, &attrs, caller)?
                    && self.member_read_permitted(path, &attrs, owner, member, caller);
                // A refusal is judged as an answer is.
                turn.check_read(path, member);
                attrs.get(member).cloned().filter(|_| admitted).ok_or_else(refused)
            })
        })?
    }

    /// The holder-gated inherited value for a bound `get` of `name` when the frame
    /// keeps none: the snapshot did not seed it (a member only ANOTHER verb declares
    /// `inherit`, restact#451, or declared values past the bound) or it did not fit.
    /// `None` when the member is not an inheritable, locally absent, instance-scoped
    /// declaration; `Some(None)` when it is but no holder admits it;
    /// `Some(Some((holder, value)))` otherwise, whatever its size. An ancestor the frame
    /// holds a write for is read as `held` leaves it.
    pub(super) fn inherit_candidate(
        &self,
        object_path: &str,
        instance_attrs: &crate::store::Attrs,
        principal: &Principal,
        name: &str,
        held: Held<'_>,
    ) -> std::result::Result<Option<Option<(String, serde_json::Value)>>, InvokeError> {
        if is_reserved_property(name) || instance_attrs.contains_key(name) {
            return Ok(None);
        }
        let Some(rule) = self.registry.resolve_property(object_path, name) else { return Ok(None) };
        rule.inherits()
            .then(|| {
                let found = self.held_values(object_path, &[&rule], principal, held, Keep::Unbounded)?;
                Ok(found.into_values().next())
            })
            .transpose()
    }

    /// Whether the bound `get` on `this` may look for member `name` at all: the name is not a hidden one and the
    /// object's `$policy.read` admits `principal`. Asked before any ancestor is read for the member.
    pub(super) fn bound_read_allowed(
        &self,
        object_path: &str,
        instance_attrs: &crate::store::Attrs,
        principal: &Principal,
        name: &str,
        pending_create: bool,
    ) -> std::result::Result<bool, InvokeError> {
        if is_reserved_property(name)
            || crate::secrets::is_mount_value_member(self.secrets_mount_pattern.as_deref(), object_path, name)
        {
            return Ok(false);
        }
        // ADR-0083 half 1: the bound `object.get` reads `object_path` (`this`).
        observe_read(object_path);
        // C1: object-level read gate, against the OBJECT's `$owner` (not the verb's).
        let judged = as_created(instance_attrs, pending_create.then(|| principal.label()));
        self.object_read_allowed_checked(object_path, &judged, principal)
    }

    /// Read decision for the `object` capability's bound `get` on `this`, evaluated
    /// against the in-invocation buffer (`instance_attrs`/`shared_attrs`) so reads
    /// see this invocation's own writes (read-your-writes). Mirrors the data plane's
    /// `read_object` authorization exactly (C1): each property's rule is resolved REGISTRY-WIDE
    /// (so a key another verb declared on this object is honored) — never from the single
    /// invoking verb's props/owner.
    ///
    /// `Err` is a store fault reading a foreign verb's `@shared/<def>` record (`Unavailable`),
    /// never "no value".
    ///
    /// The whole-object `$policy.read` gate and the hidden names are [`bound_read_allowed`](Self::bound_read_allowed)'s,
    /// which the caller has asked. `note` gets the `shared_attrs` value (`None`: absent) of a `shared` name of
    /// `def_path` the principal may read, and nothing for a refused one.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn buffered_prop_read_checked(
        &self,
        object_path: &str,
        instance_attrs: &crate::store::Attrs,
        shared_attrs: &crate::store::Attrs,
        inherited: &BTreeMap<String, (String, serde_json::Value)>,
        def_path: &str,
        principal: &Principal,
        name: &str,
        pending_create: bool,
        note: &mut dyn FnMut(Option<&serde_json::Value>),
    ) -> std::result::Result<Option<serde_json::Value>, InvokeError> {
        Ok(match self.registry.resolve_property(object_path, name) {
            Some(rule) => {
                // F1: `owner` in an instance-scope ACL is the bound object's `$owner`; a
                // shared rule names its verb owners instead.
                let owner = acl_owner_of(instance_attrs, pending_create.then(|| principal.label()));
                // A secret reference shows no list but its own (ADR-0094 D4.1), whatever `def_path` is.
                if rule.is_shared()
                    && crate::secrets::is_mount_list_member(self.secrets_mount_pattern.as_deref(), object_path, name)
                {
                    return Ok(None);
                }
                if let Some(home) = rule.shared_path().filter(|home| *home != def_path) {
                    // Shared state declared by ANOTHER verb: ACL-gated, read from that
                    // verb's own `@shared` key (the invoking verb's buffer never holds
                    // it). The bound object's `$policy` does not gate component-private
                    // shared state of a foreign verb. A `prop:` matcher resolves
                    // against the BOUND object's instance attrs (ADR-0042).
                    if !rule.admits_read(principal, &owner, instance_attrs) {
                        return Ok(None);
                    }
                    let key = format!("@shared/{home}");
                    let shared = self.store.get_attrs(&key).map_err(|e| store_fault(&key, "read", &e))?;
                    return Ok(shared.get(name).cloned());
                }
                // Own-shared (buffer) or instance (buffer): the per-property ACLs,
                // scope routing and the `inherit`-only default are the same decision
                // the data plane makes — reuse it.
                // An `inherit` property the object does not store: the holder-gated
                // value already admitted for this principal (ADR-0112 A3), if any.
                // restact#451: `inherited` also carries members only ANOTHER verb
                // declares (resolved on first `get`, see `inherit_candidate`).
                // restact#449: record the holder that supplied the value.
                // An absent object (nothing stored or buffered) has no inherited value
                // and no default (restact#539).
                if rule.inherits() && instance_attrs.is_empty() {
                    return Ok(None);
                }
                if rule.inherits() && !instance_attrs.contains_key(name) {
                    let pattern = self.secrets_mount_pattern.as_deref();
                    if crate::secrets::is_mount_list_member(pattern, object_path, name) {
                        return Ok(None);
                    }
                    let held = inherited.get(name).cloned();
                    if let Some((holder, v)) = held {
                        observe_read(&holder);
                        return Ok(Some(v));
                    }
                }
                if rule.is_shared() && rule.admits_read(principal, &owner, instance_attrs) {
                    note(shared_attrs.get(name));
                }
                prop_read(Some(&rule), principal, &owner, instance_attrs, shared_attrs, name)
            }
            // Undeclared → instance-scoped, public per-property read; the value comes
            // from the buffer. (`bound_read_allowed` already asked the object's `$policy.read`.)
            None => instance_attrs.get(name).cloned(),
        })
    }

    /// [`buffered_prop_read_checked`](Self::buffered_prop_read_checked) read as lossy: a store
    /// fault is no value. Test fixtures only.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn buffered_prop_read(
        &self,
        object_path: &str,
        instance_attrs: &crate::store::Attrs,
        shared_attrs: &crate::store::Attrs,
        inherited: &BTreeMap<String, (String, serde_json::Value)>,
        def_path: &str,
        principal: &Principal,
        name: &str,
        pending_create: bool,
    ) -> Option<serde_json::Value> {
        if !self.bound_read_allowed(object_path, instance_attrs, principal, name, pending_create).unwrap_or(false) {
            return None;
        }
        self.buffered_prop_read_checked(
            object_path,
            instance_attrs,
            shared_attrs,
            inherited,
            def_path,
            principal,
            name,
            pending_create,
            &mut |_| (),
        )
        .ok()
        .flatten()
    }

    /// `final` (write-once) for an instance-scoped member is decided against the
    /// invocation's OVERLAID view (the stored value plus this invocation's own
    /// writes), so a second `set` of a final member in one invocation is refused
    /// at the call, like shared-scope `final`. The ACL, `prop:` and policy
    /// context stay on the stored view (restact#448).
    pub(crate) fn overlay_final_violation(
        &self,
        object_path: &str,
        name: &str,
        overlay: &crate::store::Attrs,
    ) -> Option<String> {
        let rule = self.registry.resolve_property(object_path, name)?;
        (!rule.is_shared() && rule.is_final() && overlay.contains_key(name))
            .then(|| format!("property '{name}' is final (write-once) and already set"))
    }

    /// Write decision for the `object` capability's bound `set` on `this`, evaluated
    /// against the STORED snapshot (`instance_attrs` is the stored view here, not the
    /// overlaid buffer; `final` is checked separately against the overlay). Mirrors the data plane's `write_object_props`
    /// authorization (C1): a DECLARED property follows every write list of its rule, resolved
    /// REGISTRY-WIDE (the `owner` matcher resolves against the OBJECT's `$owner`, or for
    /// `shared` state each list's verb owner) plus `final`/scope; an UNDECLARED
    /// property is gated by the object-level `$policy.write` (using the object's
    /// `$owner`) — not on a write decided as a creation, so first-writer-owns still holds.
    /// Returns whether the property is `shared`-scoped so the caller routes the
    /// buffered write to the right map.
    ///
    /// A refusal for authority on an EXISTING object the caller may not read is answered as
    /// the same write is at that path with nothing stored: the authority refusal, else
    /// `not-found`. A `set` then walks the admission rules too ([`BoundDecision::Hidden`]).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn buffered_prop_write_check(
        &self,
        object_path: &str,
        instance_attrs: &crate::store::Attrs,
        shared_attrs: &crate::store::Attrs,
        def_path: &str,
        principal: &Principal,
        name: &str,
        pending_create: bool,
    ) -> Result<bool, Deny> {
        let decided = self.buffered_set_check(
            object_path,
            instance_attrs,
            shared_attrs,
            def_path,
            principal,
            name,
            pending_create,
        )?;
        match decided {
            BoundDecision::Shared => Ok(true),
            BoundDecision::Object => Ok(false),
            BoundDecision::Hidden => {
                Err(Deny::Refused { code: "not-found".to_string(), detail: "object not found".to_string() })
            }
        }
    }

    /// [`Self::buffered_prop_write_check`] for a `set`, which has more to ask of a hidden object.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn buffered_set_check(
        &self,
        object_path: &str,
        instance_attrs: &crate::store::Attrs,
        shared_attrs: &crate::store::Attrs,
        def_path: &str,
        principal: &Principal,
        name: &str,
        pending_create: bool,
    ) -> Result<BoundDecision, Deny> {
        let decided = self.buffered_prop_write_decide(
            object_path,
            instance_attrs,
            shared_attrs,
            def_path,
            principal,
            name,
            pending_create,
        );
        // Past the depth limit the empty path answers before any gate, so every gate's refusal
        // is re-asked, except a store fault told to the row's recorded owner.
        let reask = match &decided {
            Err(Deny::Forbidden(_) | Deny::PropertyForbidden(_)) => true,
            Err(Deny::Refused { code, .. }) => {
                past_new_object_depth(object_path)
                    && (code == "not-found" || (code == "unavailable" && !is_recorded_owner(instance_attrs, principal)))
            }
            _ => false,
        };
        if !reask
            || pending_create
            || instance_attrs.is_empty()
            || self.write_policy(object_path, instance_attrs, principal).allows_read(principal)
        {
            return Ok(if decided? { BoundDecision::Shared } else { BoundDecision::Object });
        }
        // A shared property refused above is refused here too, so what follows is an object write.
        let empty = BTreeMap::new();
        self.buffered_prop_write_decide(object_path, &empty, shared_attrs, def_path, principal, name, true)?;
        Ok(BoundDecision::Hidden)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn buffered_prop_write_decide(
        &self,
        object_path: &str,
        instance_attrs: &crate::store::Attrs,
        shared_attrs: &crate::store::Attrs,
        def_path: &str,
        principal: &Principal,
        name: &str,
        pending_create: bool,
    ) -> Result<bool, Deny> {
        let shared = self.buffered_prop_write_authz(
            object_path,
            instance_attrs,
            shared_attrs,
            def_path,
            principal,
            name,
            pending_create,
        )?;
        // ADR-0094 D1 rule 1 / restact#327: the connector birth rule, AFTER
        // the authorization gates (an unauthorized writer never learns the prefix),
        // at the call so the guest sees the refusal. Shared state writes no object.
        if !shared {
            // A birth is an absent object, as on the data plane (restact#418).
            let creating = pending_create || instance_attrs.is_empty();
            // Creation admission was decided above, at the call, so a creator the anchor
            // denies got that refusal and never learns the connector prefix from the birth
            // refusal (mirrors the atomic `set-at` order).
            self.connector_birth_check(object_path, creating).map_err(|e| match e {
                InvokeError::Refused { code, detail } => Deny::Refused { code, detail },
                other => Deny::Forbidden(other.to_string()),
            })?;
        }
        Ok(shared)
    }

    /// A held write stamps no `$policy`, so it cannot pass the creation rule: on the secrets mount a caller who
    /// may not read a reference writes it only by its own `$policy` (ADR-0087 D6). Runs before the `final`
    /// check, on a policy the caller has already resolved, so it never hides a store fault.
    pub(crate) fn mount_own_grant_gate(
        &self,
        object_path: &str,
        current: &crate::store::Attrs,
        effective: &EffectivePolicy<'_>,
        principal: &Principal,
    ) -> std::result::Result<(), InvokeError> {
        if self.is_secret_mount_path(object_path) && effective.judged_as_creation(current, principal) {
            return Err(InvokeError::Forbidden(format!("may not write '{object_path}'")));
        }
        Ok(())
    }

    /// A stored object whose governing policy cannot be resolved is a store fault for every
    /// caller, readers and non-readers alike, so it is answered before the hidden or forbidden
    /// rule. Only instance-scope writes reach it: shared state writes no object.
    fn bound_policy<'a>(
        &self,
        object_path: &str,
        instance_attrs: &'a crate::store::Attrs,
        principal: &Principal,
        pending_create: bool,
    ) -> Result<Option<EffectivePolicy<'a>>, Deny> {
        let stored = !pending_create && !instance_attrs.is_empty();
        let eff = (stored || !decided_as_creation(instance_attrs))
            .then(|| self.write_policy(object_path, instance_attrs, principal));
        if let (true, Some(e)) = (stored, &eff) {
            e.require_resolved().map_err(|err| match err {
                InvokeError::Unavailable(detail) => Deny::Refused { code: "unavailable".to_string(), detail },
                other => Deny::Forbidden(other.to_string()),
            })?;
            self.mount_own_grant_gate(object_path, instance_attrs, e, principal)
                .map_err(|e| Deny::Forbidden(e.to_string()))?;
        }
        Ok(eff)
    }

    /// Creation admission for a bound write, decided AT THE CALL so the guest sees the
    /// refusal and no refused creation is lost at commit. A marked anchor's `write` policy
    /// must admit the caller, and with the governed-creation gate on and no anchor a verb's
    /// creating write is refused (a verb never writes `$policy`). A creation is answered as a
    /// foreign `set-at` is: `not-found` where the caller may not even read under the anchor,
    /// else `forbidden`. The same gate governs a write to a stored object with neither `$owner` nor
    /// `$policy` (restact#375): a reader refused is told it may not write the object, a non-reader
    /// is answered `not-found`. A bound write to any other stored object is left to the ordinary
    /// write gates.
    fn creation_gate_at_call(
        &self,
        object_path: &str,
        instance_attrs: &crate::store::Attrs,
        principal: &Principal,
        pending_create: bool,
    ) -> Result<(), Deny> {
        if !decided_as_creation(instance_attrs) {
            return Ok(());
        }
        let existing = !pending_create && !instance_attrs.is_empty();
        self.check_creation_gate(object_path, instance_attrs, principal, false).map_err(|e| match e {
            InvokeError::Unavailable(detail) => Deny::Refused { code: "unavailable".to_string(), detail },
            InvokeError::NotFound => {
                Deny::Refused { code: "not-found".to_string(), detail: "object not found".to_string() }
            }
            InvokeError::Forbidden(_) if existing => Deny::Forbidden(format!("may not write '{object_path}'")),
            InvokeError::Forbidden(m) => Deny::Forbidden(m),
            other => Deny::Forbidden(other.to_string()),
        })
    }

    /// The connector birth rule (ADR-0094) for a verb-tier write, which never
    /// carries `$policy` (R2): a CREATE under the declared connector prefix refuses.
    /// Inert unless `RESTACT_EGRESS_CONNECTOR_PREFIX` is configured.
    pub(crate) fn connector_birth_check(
        &self,
        object_path: &str,
        creating: bool,
    ) -> std::result::Result<(), InvokeError> {
        match crate::egress::connector_birth_refusal(
            self.egress_connector_prefix.as_deref(),
            object_path,
            creating,
            None,
        ) {
            Some(e) => Err(InvokeError::Refused { code: e.code.to_string(), detail: e.detail }),
            None => Ok(()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn buffered_prop_write_authz(
        &self,
        object_path: &str,
        instance_attrs: &crate::store::Attrs,
        shared_attrs: &crate::store::Attrs,
        def_path: &str,
        principal: &Principal,
        name: &str,
        pending_create: bool,
    ) -> Result<bool, Deny> {
        if is_reserved_property(name) {
            return Err(Deny::Forbidden(format!("'{name}' is in a reserved namespace")));
        }
        // restact#257 / ADR-0109 D12: a bound `set` on a reserved delegation path
        // (reached through compose; the HTTP route is shadowed) is a policy denial.
        if crate::grants::is_reserved_object_path(object_path) {
            return Err(Deny::Forbidden(format!("may not write '{object_path}' (reserved path)")));
        }
        // ADR-0087 R1 — see `object_set_at`'s identical check. This is the BOUND
        // `object.set` path (and bound `object.set-at`, which routes through it),
        // so it needs its own copy of the refusal.
        if crate::secrets::is_mount_reserved_member(self.secrets_mount_pattern.as_deref(), object_path, name) {
            return Err(Deny::Forbidden(format!("'{name}' is reserved on the secrets mount at '{object_path}'")));
        }
        // ADR-0087 (fix round 2, I1): a buffered write never CREATES a secrets-mount
        // object — refused HERE, at the call, so the verb sees the error instead of
        // losing the write at commit (the commit-time recheck stays as the race
        // backstop). Only a slot with a `$owner` or a `$policy` (born through the
        // 'seal' verb or a stamped write) may be written by a bound `set`.
        let resolved = self.registry.resolve_property(object_path, name);
        // Shared state writes no object, so the mount's birth rule does not reach it.
        let shared_name = resolved.as_ref().is_some_and(PropertyRule::is_shared);
        // A shared row is not an object, so writing one creates none.
        if !shared_name && pending_create && past_new_object_depth(object_path) {
            return Err(Deny::Refused { code: "invalid-input".to_string(), detail: new_object_depth_detail() });
        }
        if !shared_name && self.is_secret_mount_path(object_path) && decided_as_creation(instance_attrs) {
            return Err(Deny::Forbidden(format!(
                "'{object_path}' is on the secrets mount and is born only through the 'seal' verb or a data-plane write"
            )));
        }
        match resolved {
            Some(rule) => {
                if rule.shared_path().is_some_and(|home| home != def_path) {
                    // A verb may not write another verb's component-private shared
                    // state through its own bound `set` (the data plane likewise
                    // refuses shared writes: "write it through a verb").
                    return Err(Deny::Forbidden(format!(
                        "property '{name}' is shared state of another verb and may not be written here"
                    )));
                }
                // restact#284: for an instance-scope member the object's own write
                // grant comes FIRST (a declared ACL only narrows it), with the same
                // denial message as the undeclared arm. Shared state writes no object,
                // so nothing narrows it (F2).
                // A shared rule's lists name their verb owners, so it takes no object owner.
                let acl_owner = if rule.is_shared() {
                    String::new()
                } else {
                    self.creation_gate_at_call(object_path, instance_attrs, principal, pending_create)?;
                    let eff = self.bound_policy(object_path, instance_attrs, principal, pending_create)?;
                    if !data_member_object_grant(instance_attrs, eff.as_ref(), principal, &mut None) {
                        return Err(Deny::Forbidden(format!("may not write '{object_path}'")));
                    }
                    acl_owner_of(
                        instance_attrs,
                        (pending_create || instance_attrs.is_empty()).then(|| principal.label()),
                    )
                };
                prop_write_check(Some(&rule), principal, &acl_owner, instance_attrs, shared_attrs, name)
            }
            None => {
                // Undeclared → instance-scoped, governed by the object-level
                // EFFECTIVE write policy — the object's own `$policy.write`, else a
                // governing anchor's (ADR-0062 full governance), else default — except
                // on a write decided as a creation, whose first writer is allowed
                // (first-writer-owns); the governed-tree first-write
                // admission is enforced at commit (`check_creation_gate`), the same
                // point the data plane stamps `$owner`.
                // ADR-0100 D4: `restact.policy` — the
                // verb-bound `object.set` write gate on an undeclared
                // property, mirroring `check_object_write`'s span for the
                // data-plane's own version of the SAME decision.
                self.creation_gate_at_call(object_path, instance_attrs, principal, pending_create)?;
                let eff = self.bound_policy(object_path, instance_attrs, principal, pending_create)?;
                let write_allowed = data_member_object_grant(instance_attrs, eff.as_ref(), principal, &mut None);
                if !write_allowed {
                    return Err(Deny::Forbidden(format!("may not write '{object_path}'")));
                }
                Ok(false)
            }
        }
    }

    /// `object.set-at` (ADR-0033): write one declared property on a FOREIGN object
    /// `path`, gated exactly as a data-plane `PUT /act/<path>` by the same caller
    /// (cross-object write-policy intersection — the confused-deputy mitigation).
    /// Rejects the reserved `@`/`$` namespaces (a verb may not set another object's
    /// `$policy`/`$owner` or forge `@shared` state); `shared`-scoped declared
    /// properties are rejected inside `write_object_props_held`.
    /// `pending` is the invocation's other creations that the owner's count has not seen yet: the count
    /// check adds them.
    #[cfg(test)]
    pub(crate) fn object_set_at(
        &self,
        path: &str,
        name: &str,
        value: serde_json::Value,
        principal: &Principal,
        pending: u64,
    ) -> std::result::Result<(), InvokeError> {
        self.object_set_at_mode(path, name, value, principal, pending, false)
    }

    /// [`Self::object_set_at`] with the check-only flag of `set-subject-at` (ADR-0173 D7).
    pub(crate) fn object_set_at_mode(
        &self,
        path: &str,
        name: &str,
        value: serde_json::Value,
        principal: &Principal,
        pending: u64,
        check_only: bool,
    ) -> std::result::Result<(), InvokeError> {
        self.object_write_at(path, name, value, principal, pending, check_only, false)
    }

    /// `object.update-at` (ADR-0230): [`Self::object_set_at`] on a stored object only,
    /// `not-found` where there is none.
    pub(crate) fn object_update_at(
        &self,
        path: &str,
        name: &str,
        value: serde_json::Value,
        principal: &Principal,
    ) -> std::result::Result<(), InvokeError> {
        self.object_write_at(path, name, value, principal, 0, false, true)
    }

    /// The refusals of a foreign path and name that need no store read.
    fn refuse_foreign_name(&self, path: &str, name: &str) -> std::result::Result<(), InvokeError> {
        refuse_over_cap(path)?;
        if !is_addressable_object_path(path) {
            return Err(InvokeError::Forbidden("object path is empty or uses the reserved '@' namespace".into()));
        }
        if is_reserved_property(name) {
            return Err(InvokeError::Forbidden(format!("'{name}' is in a reserved namespace")));
        }
        // ADR-0087 R1: `value`/`version` are mount-reserved on a configured
        // secrets mount — no guest is ever on the value path, and `version` is
        // mediation-owned (a write-granted verb could otherwise desync the
        // reference from the backend). Checked here (not just at the data
        // plane) so a verb-tier foreign write is refused identically whether it
        // runs in-process or inside a RESTACT_ISOLATION=process worker (a worker
        // is handed the parent's resolved `secrets_mount_pattern`).
        if crate::secrets::is_mount_reserved_member(self.secrets_mount_pattern.as_deref(), path, name) {
            return Err(InvokeError::Forbidden(format!("'{name}' is reserved on the secrets mount at '{path}'")));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn object_write_at(
        &self,
        path: &str,
        name: &str,
        value: serde_json::Value,
        principal: &Principal,
        pending: u64,
        check_only: bool,
        never_creates: bool,
    ) -> std::result::Result<(), InvokeError> {
        self.refuse_foreign_name(path, name)?;
        let mut incoming = BTreeMap::new();
        incoming.insert(name.to_string(), value);
        // The capability write does not surface create-vs-change; discard the flag.
        self.write_object_props_mode(
            path,
            principal,
            incoming,
            &BTreeSet::new(),
            never_creates,
            None,
            CreateOrigin::VerbFrame,
            pending,
            check_only,
        )
        .map(|_| ())
    }

    /// `object.remove-at` (ADR-0127 D1): remove one data property of a FOREIGN object `path`,
    /// authorized exactly as [`object_set_at`](Self::object_set_at) of the same name, committed
    /// synchronously. `not-found` when no object is stored (a removal never creates one);
    /// a removal that finds the property unset succeeds and changes nothing.
    pub(crate) fn object_remove_at(
        &self,
        path: &str,
        name: &str,
        principal: &Principal,
    ) -> std::result::Result<(), InvokeError> {
        self.refuse_foreign_name(path, name)?;
        let removals: BTreeSet<String> = std::iter::once(name.to_string()).collect();
        self.write_object_props_as(path, principal, BTreeMap::new(), &removals, true, None, CreateOrigin::VerbFrame, 0)
            .map(|_| ())
    }

    /// `object.set-at-if` (ADR-0061, feature `object-cas`): a per-property
    /// compare-and-swap. Write `value` to property `name` on `path` ONLY IF the
    /// property's current committed value (exactly what `get-at` would return for
    /// this caller) equals `expected` — `None` meaning "iff absent". The compare and
    /// the write are one atomic step under the object's write lock, so two racing
    /// CAS writers can never both succeed (the loser gets `PreconditionFailed`),
    /// giving verbs a lost-update-free read-modify-write retry loop over JSON-encoded
    /// collection state. Gated exactly as [`object_set_at`](Self::object_set_at)
    /// (cross-object write-policy intersection, reserved-name + `shared`-scope
    /// refusal), and — like a foreign `set-at` — always commits synchronously (a CAS
    /// against committed state is meaningless if buffered).
    /// `pending` is the invocation's other creations that the owner's count has not seen yet: the count
    /// check adds them.
    pub(crate) fn object_set_at_if(
        &self,
        path: &str,
        name: &str,
        value: serde_json::Value,
        expected: Option<serde_json::Value>,
        principal: &Principal,
        pending: u64,
    ) -> std::result::Result<Option<crate::store::Attrs>, InvokeError> {
        self.object_set_at_if_since(path, name, value, expected, principal, pending, None)
    }

    /// [`object_set_at_if`](Self::object_set_at_if) for a frame's own object, whose copy was loaded at `since`: a
    /// value whose declaration was removed since is not stored.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn object_set_at_if_since(
        &self,
        path: &str,
        name: &str,
        value: serde_json::Value,
        expected: Option<serde_json::Value>,
        principal: &Principal,
        pending: u64,
        since: Option<&crate::registry::TrailMark>,
    ) -> std::result::Result<Option<crate::store::Attrs>, InvokeError> {
        let pre = WritePrecondition::Cas { compare: name.to_string(), expected, called: "set-at-if" };
        self.object_cas_at(path, name, value, pre, principal, pending, false, since)
    }

    /// `object.update-at-if` (ADR-0230): write `name` on a stored object only, while its property
    /// `compare` (default `name`) equals `expected`. `not-found` where nothing is stored, before any
    /// comparison. Commits at the call, as [`Self::object_set_at_if`] does; `since` as in
    /// [`Self::object_set_at_if_since`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn object_update_at_if(
        &self,
        path: &str,
        name: &str,
        value: serde_json::Value,
        expected: Option<serde_json::Value>,
        compare: Option<&str>,
        principal: &Principal,
        since: Option<&crate::registry::TrailMark>,
    ) -> std::result::Result<Option<crate::store::Attrs>, InvokeError> {
        let compare = compare.unwrap_or(name);
        if compare != name {
            // Refused as `name` is; the write core judges `name` itself.
            self.refuse_foreign_name(path, compare)?;
            if self.registry.resolve_property(path, compare).is_some_and(|r| r.is_shared()) {
                return Err(InvokeError::Forbidden(format!("property '{compare}' is shared-scoped")));
            }
        }
        let pre = WritePrecondition::Cas { compare: compare.to_string(), expected, called: "update-at-if" };
        self.object_cas_at(path, name, value, pre, principal, 0, true, since)
    }

    #[allow(clippy::too_many_arguments)]
    fn object_cas_at(
        &self,
        path: &str,
        name: &str,
        value: serde_json::Value,
        pre: WritePrecondition,
        principal: &Principal,
        pending: u64,
        never_creates: bool,
        since: Option<&crate::registry::TrailMark>,
    ) -> std::result::Result<Option<crate::store::Attrs>, InvokeError> {
        self.refuse_foreign_name(path, name)?;
        let mut incoming = BTreeMap::new();
        incoming.insert(name.to_string(), value);
        self.write_object_props_row(
            path,
            principal,
            incoming,
            &BTreeSet::new(),
            never_creates,
            Some(pre),
            CreateOrigin::VerbFrame,
            pending,
            false,
            false,
            since,
        )
        .map(|(_, row)| row)
    }

    /// Evaluate an atomic write [`WritePrecondition`](WritePrecondition) against the
    /// object's freshly-reloaded committed `current` attrs. Called ONLY from inside
    /// the object's write lock (`write_object_props_row` / `object_delete`), which is
    /// what makes the check-and-write one indivisible compare-and-swap (ADR-0061).
    /// Pure over `current` (its own ancestor reads for inheritance/ETag are lock-free
    /// `get_attrs` snapshots — the same discipline value inheritance already uses —
    /// so the deadlock-safety rule "never a nested lock" is preserved).
    pub(crate) fn check_precondition(
        &self,
        object_path: &str,
        principal: &Principal,
        current: &crate::store::Attrs,
        pre: &WritePrecondition,
    ) -> std::result::Result<(), InvokeError> {
        match pre {
            WritePrecondition::Http(_) => Ok(()),
            WritePrecondition::IfMatch(want) => {
                // The tag is the one `GET` serves (ADR-0148), so `If-Match` here means exactly
                // what it meant in the old handler-level check, just now under the lock.
                let tag = self.current_etag(object_path, principal, current)?;
                if !crate::data_plane::if_match_satisfied(&tag, want) {
                    return Err(InvokeError::PreconditionFailed(format!(
                        "If-Match did not match the current state of /act/{object_path}"
                    )));
                }
                Ok(())
            }
            WritePrecondition::Cas { compare, expected, called } => {
                // Compare against precisely what a `get-at` would return for this
                // caller (ACL- and inheritance-consistent), so the verb's retry loop
                // (`prev = getAt(...)`; `setAtIf(..., prev)`) is exact. `None` =
                // "iff the property is absent" (a create-if-absent).
                // Noted before any holder's row is read.
                let noted = self.registry.declaration_mark();
                // A principal who may not read the property is told only that the swap did not
                // apply, whatever `expected` is: a comparison would otherwise leak the value.
                let readable =
                    current.is_empty() || self.may_read_property(object_path, compare, principal, current)?;
                let met = readable && {
                    let observed = self.object_get_at_in(
                        object_path,
                        compare,
                        principal,
                        current,
                        false,
                        Held::NOTHING,
                        &mut |_, _| (),
                    )?;
                    &observed == expected
                };
                // An unstored member is what the declarations give, so one of them changing during the look-up
                // answers `unavailable`. A write lock is held, so the look-up is not repeated.
                if !current.contains_key(compare) && self.registry.read_changed(object_path, compare, noted) {
                    return Err(super::redeclared());
                }
                if !met {
                    return Err(cas_unmet(called, compare, object_path));
                }
                Ok(())
            }
        }
    }

    /// May `principal` read member `name` of the stored object `attrs`: the object-level read
    /// grant and, for a declared member, its ACL, as `get-at` applies them.
    pub(crate) fn may_read_property(
        &self,
        object_path: &str,
        name: &str,
        principal: &Principal,
        attrs: &crate::store::Attrs,
    ) -> std::result::Result<bool, InvokeError> {
        if !self.object_read_allowed_checked(object_path, attrs, principal)? {
            return Ok(false);
        }
        Ok(match self.registry.resolve_property(object_path, name) {
            Some(rule) => {
                rule.admits_read(principal, &acl_owner_of(attrs, None), attrs)
                    // An unstored `inherit` member reads through its nearest readable holder.
                    || (rule.inherits()
                        && !attrs.contains_key(name)
                        && self.has_holder(object_path, &rule, principal)?)
            }
            None => true,
        })
    }

    /// A write's whole precondition (the atomic compare and the data-plane `If-Match` /
    /// `If-None-Match` pair) against `current`. Run after the authorization gates, so a
    /// caller refused by them never learns whether the stored value matched.
    pub(crate) fn check_write_precondition(
        &self,
        object_path: &str,
        principal: &Principal,
        current: &crate::store::Attrs,
        pre: &WritePrecondition,
    ) -> std::result::Result<(), InvokeError> {
        self.check_precondition(object_path, principal, current, pre)?;
        if let WritePrecondition::Http(h) = pre {
            self.check_http_preconditions(object_path, principal, current, h)?;
        }
        Ok(())
    }

    /// The caller-visible ETag of the object's current state (ADR-0148 D6), or `None`
    /// when it is absent or not readable by `principal`.
    fn current_etag(
        &self,
        object_path: &str,
        principal: &Principal,
        current: &crate::store::Attrs,
    ) -> std::result::Result<Option<String>, InvokeError> {
        Ok(self.read_object_tagged_from(object_path, current, principal)?.map(|(_, t)| t))
    }

    /// Does `attrs` hold a binary value this object serves as one? A secrets-mount slot never does.
    fn serves_blob(&self, object_path: &str, attrs: &crate::store::Attrs) -> bool {
        attrs.contains_key("$blob") && !self.is_secret_mount_path(object_path)
    }

    /// The caller-readable map and its tag from ONE `get_attrs` snapshot (ADR-0148 D6).
    pub(crate) fn read_object_tagged_checked(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<(crate::store::Attrs, String)>, InvokeError> {
        if !is_addressable_object_path(object_path) {
            return Ok(None);
        }
        let attrs = self.store.get_attrs(object_path).map_err(|e| store_fault(object_path, "read", &e))?;
        self.read_object_tagged_from(object_path, &attrs, principal)
    }

    /// [`read_object_tagged_checked`](Self::read_object_tagged_checked) with the withheld members of
    /// [`read_object_withheld`](Self::read_object_withheld).
    pub(crate) fn read_object_tagged_withheld(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<(crate::store::Attrs, String, Vec<Withheld>)>, InvokeError> {
        if !is_addressable_object_path(object_path) {
            return Ok(None);
        }
        let attrs = self.store.get_attrs(object_path).map_err(|e| store_fault(object_path, "read", &e))?;
        let Some((readable, withheld)) = self.read_withheld_from(object_path, &attrs, principal, None)? else {
            return Ok(None);
        };
        let (readable, tag) = self.tagged(object_path, &attrs, readable);
        Ok(Some((readable, tag, withheld)))
    }

    fn read_object_tagged_from(
        &self,
        object_path: &str,
        attrs: &crate::store::Attrs,
        principal: &Principal,
    ) -> std::result::Result<Option<(crate::store::Attrs, String)>, InvokeError> {
        let readable = self.read_object_from_attrs(object_path, attrs, principal)?;
        Ok(readable.map(|readable| self.tagged(object_path, attrs, readable)))
    }

    /// The ONE tag computation, behind `object_get_repr`, `current_etag` and `read_object_tagged_checked`
    /// (ADR-0148 D1/D2). The basis is the caller-readable map (the same read gate for JSON and
    /// binary), plus `$blob`/`$blob-type` for a binary value, plus the object's own stored
    /// `$owner` and `$policy`, verbatim. Reserved names never appear in a readable map, so the
    /// added members are removed again before the map is returned.
    fn tagged(
        &self,
        object_path: &str,
        attrs: &crate::store::Attrs,
        mut basis: crate::store::Attrs,
    ) -> (crate::store::Attrs, String) {
        let mut extra: Vec<&str> = vec!["$owner", "$policy"];
        if self.serves_blob(object_path, attrs) {
            extra.extend(["$blob", "$blob-type"]);
        }
        extra.retain(|k| match attrs.get(*k) {
            Some(v) => {
                basis.insert((*k).to_string(), v.clone());
                true
            }
            None => false,
        });
        let tag = self.page_token_key.object_tag(object_path, &crate::canonical_json::canonical_json_map(&basis));
        for k in extra {
            basis.remove(k);
        }
        (basis, tag)
    }

    /// Evaluate the data-plane `If-Match` / `If-None-Match` pair against the
    /// object's freshly reloaded `current` attrs, `If-Match` first (RFC 9110
    /// 13.2.2). Called only inside the object's write lock and only AFTER the write
    /// authorization gates, so an unauthorized caller never learns whether the
    /// object exists. `If-Match` is a strong comparison and needs a representation the
    /// caller can read (`*` included), so an absent or unreadable object fails it. `If-None-Match: *`
    /// refuses when the object has any stored data, a tag list refuses when a member
    /// weakly matches the current ETag.
    pub(crate) fn check_http_preconditions(
        &self,
        object_path: &str,
        principal: &Principal,
        current: &crate::store::Attrs,
        pre: &crate::Preconditions,
    ) -> std::result::Result<(), InvokeError> {
        // A malformed header or a refused query is answered here, after the caller's authority was
        // established by the gates that precede this call.
        if let Some(e) = pre.refusal() {
            return Err(e);
        }
        if pre.if_match.is_none() && pre.if_none_match.is_none() {
            return Ok(());
        }
        // The tag is computed only when a condition compares it: `If-None-Match: *` is decided by existence.
        let compared =
            pre.if_match.is_some() || matches!(&pre.if_none_match, Some(t) if !matches!(t, crate::EntityTags::Star));
        let etag = if compared { self.current_etag(object_path, principal, current)? } else { None };
        if let Some(want) = &pre.if_match {
            // A caller who may not read the object holds no tag, so `If-Match` (`*`
            // included) never holds for them: a pass would tell them the object exists.
            let satisfied = etag.as_deref().is_some_and(|t| match want {
                crate::EntityTags::Star => true,
                tags => tags.admits_strong(t),
            });
            if !satisfied {
                return Err(InvokeError::PreconditionFailed(format!(
                    "If-Match did not match the current state of /act/{object_path}"
                )));
            }
        }
        if let Some(want) = &pre.if_none_match {
            let refused = match want {
                crate::EntityTags::Star => !current.is_empty(),
                tags => etag.as_deref().is_some_and(|t| tags.matches_weak(t)),
            };
            if refused {
                return Err(InvokeError::PreconditionFailed(format!(
                    "If-None-Match matched the current state of /act/{object_path}"
                )));
            }
        }
        Ok(())
    }

    // ---- Prefix-inherited object policy (ADR-0062) -------------------------

    /// The nearest **marked governing anchor** strictly above `object_path`: the
    /// first strict ancestor (nearest-first, the [`ancestor_paths`] order) whose
    /// stored `$policy` carries `inherit:true`. An UNMARKED ancestor policy
    /// governs only its own object, so the walk skips past it and keeps looking
    /// (the marker's meaning is precisely "this policy governs my subtree").
    /// Returns `None` — never walks — when the feature is disabled, so the whole
    /// resolver collapses to today's per-object behavior. `get_attrs` reads are
    /// lock-free point-in-time snapshots (no store lock is held across the walk),
    /// preserving the deadlock-safety rule. A read decides on what was stored when it
    /// looked; a write that makes an object newly governed also holds the anchor (ADR-0209).
    ///
    /// **Fails closed (restact#205).** A store error reading ANY ancestor record,
    /// or an ancestor `$policy` that is present but malformed, is surfaced as `Err`,
    /// never skipped: skipping would let a farther folder or a default answer in the
    /// anchor's place. Callers decide what an `Err` means; every
    /// one denies (a refusal for a gate, a deny-all [`EffectivePolicy`] for a read).
    pub(crate) fn nearest_marked_anchor(
        &self,
        object_path: &str,
    ) -> std::result::Result<Option<AnchorRecord>, AnchorWalkError> {
        self.walk_governing_ancestors(object_path, None)
    }

    /// The walk behind [`nearest_marked_anchor`](Self::nearest_marked_anchor) and the creation gate, with `visit`
    /// called on each ancestor record it reads. `None` without walking where folder rules are off.
    fn walk_governing_ancestors(
        &self,
        object_path: &str,
        visit: Option<&mut AncestorVisitor<'_>>,
    ) -> std::result::Result<Option<AnchorRecord>, AnchorWalkError> {
        if !self.policy_inheritance {
            return Ok(None);
        }
        match self.climb(object_path, Seek::Anchor, None, visit)? {
            Climbed::Anchor(anchor) => Ok(Some(anchor)),
            Climbed::Nearest(_) => Ok(None),
        }
    }

    /// The one walk up `object_path`'s ancestors, nearest first, skipping those in `skip`. It ends at a marked anchor.
    /// Unless `seek` is only for an anchor, it also answers the nearest ancestor that stores a `$policy`, and ends
    /// there where no anchor can follow. `visit` is called on each record read, the anchor included; records are asked
    /// of the memo only when there is a visitor.
    fn climb(
        &self,
        object_path: &str,
        seek: Seek,
        skip: Option<&BTreeSet<String>>,
        mut visit: Option<&mut AncestorVisitor<'_>>,
    ) -> std::result::Result<Climbed, AnchorWalkError> {
        let mut floor = ancestor_memo_floor(object_path);
        let holder = seek != Seek::Anchor;
        let mut nearest = None;
        for anc in ancestor_paths(object_path) {
            if skip.is_some_and(|s| s.contains(&anc)) {
                continue;
            }
            let need = if visit.is_some() {
                Need::Record
            } else if holder && nearest.is_none() {
                Need::Holder(&["$policy"])
            } else {
                Need::Governance
            };
            let found = self.ancestor(&anc, &mut floor, need).map_err(|e| AnchorWalkError::Store(e.to_string()))?;
            if let Some(visit) = visit.as_mut() {
                // Skipping a record would leave the replay floor too low.
                let Some(record) = &found.record else {
                    return Err(AnchorWalkError::Store("an ancestor record is missing from the walk".to_string()));
                };
                visit(&anc, record);
            }
            match &found.governance {
                // An unmarked ancestor policy governs only itself; keep walking.
                Governance::GovernsNothing => {}
                Governance::Anchor(record) => return Ok(Climbed::Anchor((anc, record.clone()))),
                Governance::Malformed(why) => return Err(AnchorWalkError::Malformed(why)),
            }
            if holder && nearest.is_none() && found.record.as_deref().is_some_and(|r| r.contains_key("$policy")) {
                nearest = Some((anc, found));
                if !self.policy_inheritance || seek == Seek::NearestHolder {
                    break;
                }
            }
        }
        Ok(Climbed::Nearest(nearest))
    }

    /// The marked anchor or nearest folder above `object_path`, ancestors in `skip` left out.
    pub(super) fn folder_above(
        &self,
        object_path: &str,
        skip: Option<&BTreeSet<String>>,
    ) -> std::result::Result<FolderAbove, AnchorWalkError> {
        Ok(match self.climb(object_path, Seek::Holder, skip, None)? {
            Climbed::Anchor(_) => FolderAbove::Anchor,
            Climbed::Nearest(None) => FolderAbove::Nothing,
            Climbed::Nearest(Some((path, found))) => {
                let record = found.record.clone();
                let Some(record) = record else {
                    return Err(AnchorWalkError::Store("an ancestor record is missing from the walk".to_string()));
                };
                let hands = hand_down(path.clone(), found)
                    .map(|h| h.map_or(Hands::default(), |h| Hands { read: h.read.is_some(), list: h.list.is_some() }));
                FolderAbove::Folder { path, record, hands }
            }
        })
    }

    /// The authorization floor of `topic`'s replay (ADR-0158 D5): the highest current-epoch mark on the
    /// object itself and, when it takes its readers from above, on every ancestor the read gate's walk reads.
    /// Events at or below it were published under authority that has since changed.
    /// A host topic has no object and no floor. `Err` is a store fault or a walk that failed closed.
    pub(crate) fn replay_floor(&self, topic: &str) -> std::result::Result<u64, InvokeError> {
        Ok(self.replay_floor_marked(topic)?.unwrap_or(0))
    }

    /// Runs `first`, the read check and then the floor (ADR-0158 D7) as one judged pass, so a reset's clear or wipe
    /// that overlaps any of them refuses all of them. `reader` is `None` where there is no object to check, `dated`
    /// is false for a frame with no seq.
    pub(crate) fn judged_topic_read(
        &self,
        topic: &str,
        reader: Option<&Principal>,
        dated: bool,
        first: &mut dyn FnMut(),
    ) -> std::result::Result<crate::executors::TopicRead, InvokeError> {
        Ok(self.registry.judged(|| {
            first();
            let admits = reader.map_or(Ok(Admits { reads: true, lists: true }), |p| self.object_admits(topic, p));
            let listed = admits.as_ref().is_ok_and(|a| a.lists);
            let readable = admits.map(|a| a.reads);
            let floor = if dated && matches!(readable, Ok(true)) { self.replay_floor(topic) } else { Ok(0) };
            crate::executors::TopicRead { readable, listed, floor }
        })?)
    }

    /// [`replay_floor`](Self::replay_floor), but `None` when no authorization mark governs `topic` at all, so a
    /// caller can tell an unmarked topic from one marked at seq 0.
    pub(crate) fn replay_floor_marked(&self, topic: &str) -> std::result::Result<Option<u64>, InvokeError> {
        if !is_addressable_object_path(topic) {
            return Ok(None);
        }
        let (epoch, boot_seq) = match self.event_bus.floor_basis() {
            Some(b) => b,
            // A worker's bus has no mark and serves no subscriber.
            None if self.event_bus.is_capturing() => return Ok(None),
            None => return Err(InvokeError::Unavailable("the event sequence could not be read".to_string())),
        };
        let own = self.store.get_attrs(topic).map_err(|e| store_fault(topic, "read", &e))?;
        let mut marked = own.contains_key(crate::replay_floor::ATTR);
        let mut floor = crate::replay_floor::mark_seq(&own, &epoch, boot_seq);
        if !own.contains_key("$policy") || takes_from_above(own.get("$policy")) {
            // A deleted object's tombstone (ADR-0158 D4) is read at every path the walk crosses, present or not,
            // so a re-created one cannot lift it.
            let mut fault: Option<std::io::Error> = None;
            let mut visit = |anc: &str, a: &crate::store::Attrs| {
                marked |= a.contains_key(crate::replay_floor::ATTR);
                floor = floor.max(crate::replay_floor::mark_seq(a, &epoch, boot_seq));
                if fault.is_none() {
                    match self.store.get_attrs(&crate::replay_floor::tombstone_key(anc)) {
                        Ok(t) => {
                            marked |= t.contains_key(crate::replay_floor::ATTR);
                            floor = floor.max(crate::replay_floor::mark_seq(&t, &epoch, boot_seq));
                        }
                        Err(e) => fault = Some(e),
                    }
                }
            };
            self.lists_above(topic, Some(&mut visit)).map_err(|e| self.anchor_walk_refusal(topic, &e))?;
            if let Some(e) = fault {
                return Err(store_fault(topic, "read", &e));
            }
        }
        Ok(marked.then_some(floor))
    }

    /// Record the authorization mark into `fresh`, the map a `$policy` change is about to commit
    /// (ADR-0158 D3). Read inside the object's critical section, so no event published before the change
    /// can sit above it. A worker's bus has none to give: a verb never changes a `$policy`, and a creation
    /// it makes begins an incarnation (ADR-0143) that no earlier event survives.
    fn stamp_replay_floor(
        &self,
        object_path: &str,
        fresh: &mut crate::store::Attrs,
    ) -> std::result::Result<(), InvokeError> {
        match crate::replay_floor::MarkSource::Bus(&self.event_bus).current() {
            Ok(Some(mark)) => crate::replay_floor::stamp(fresh, &mark),
            Ok(None) => {}
            Err(e) => {
                emit_fault_record(format!(
                    "replay floor unreadable for '{}': {e}",
                    crate::egress::escape_field(object_path)
                ));
                return Err(InvokeError::Unavailable("the event sequence could not be read".to_string()));
            }
        }
        Ok(())
    }

    /// [`stamp_replay_floor`](Self::stamp_replay_floor) for a commit that changed a property a `prop:` read
    /// matcher names (ADR-0158 D11). A worker's bus has no counter to read, so its commit stores `pending`,
    /// which the floor treats as above every retained event, until the parent dates it after the run.
    pub(crate) fn stamp_prop_replay_floor(
        &self,
        object_path: &str,
        fresh: &mut crate::store::Attrs,
    ) -> std::result::Result<(), InvokeError> {
        if self.event_bus.is_capturing() {
            fresh.insert(crate::replay_floor::ATTR.to_string(), self.event_bus.pending_mark().into());
            self.event_bus.note_pending(object_path);
            return Ok(());
        }
        self.stamp_replay_floor(object_path, fresh)
    }

    /// Replace a worker's `pending` mark on `object_path`, and on its tombstone, with a real one once the run
    /// is over (ADR-0158 D4, D11). Each swap is a compare-and-set under the object's lock: a value that is no
    /// longer `pending` (a newer authorization change recorded its own mark) is left alone. False when a fault left it.
    pub(crate) fn replace_pending_replay_floor(&self, object_path: &str) -> bool {
        if !is_addressable_object_path(object_path) {
            return true;
        }
        let r = self.coordinator.with_locks(&[object_path], &mut || {
            let pending = |a: &crate::store::Attrs| {
                a.get(crate::replay_floor::ATTR).and_then(|v| v.as_str()).is_some_and(crate::replay_floor::is_pending)
            };
            let mut attrs = self.store.get_attrs(object_path).map_err(|e| store_fault(object_path, "read", &e))?;
            if pending(&attrs) {
                self.stamp_replay_floor(object_path, &mut attrs)?;
                self.store.put_attrs(object_path, &attrs).map_err(|e| store_fault(object_path, "write", &e))?;
            }
            let key = crate::replay_floor::tombstone_key(object_path);
            let tomb = self.store.get_attrs(&key).map_err(|e| store_fault(object_path, "read", &e))?;
            if pending(&tomb) {
                let mut fresh = crate::store::Attrs::new();
                self.stamp_replay_floor(object_path, &mut fresh)?;
                // No mark to give leaves `pending` in place.
                if !fresh.is_empty() {
                    self.store.put_attrs(&key, &fresh).map_err(|e| store_fault(object_path, "write", &e))?;
                }
            }
            Ok(())
        });
        // A fault leaves `pending`, which withholds everything until the next authorization change.
        if let Err(e) = r {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_EVENTS,
                "warning: could not replace a pending replay-floor mark on '{}': {e}",
                crate::egress::escape_field(object_path)
            );
            return false;
        }
        true
    }

    /// What deleting the object with these attributes leaves at its path. A fresh mark where the delete can change
    /// who reads what is, or will be, below it: its `$policy` governs there or hands reading down, or it stands
    /// below a folder that hands reading down and has a `$policy` or a mark. Elsewhere a marked object leaves the
    /// mark that stands ([`left_by_delete`](crate::replay_floor::left_by_delete)).
    fn tombstone_for(
        &self,
        object_path: &str,
        attrs: &crate::store::Attrs,
    ) -> std::result::Result<Tombstone, InvokeError> {
        let stored = attrs.str_of("$policy").and_then(crate::store::parse_object_policy);
        if stored.is_some_and(|r| r.inherit == crate::store::Inherit::Folder || r.inherit.hands_read()) {
            return Ok(Tombstone::Fresh);
        }
        let mark = attrs.get(crate::replay_floor::ATTR);
        if !attrs.contains_key("$policy") && mark.is_none() {
            return Ok(Tombstone::Nothing);
        }
        let above = self.folder_above(object_path, None).map_err(|e| self.anchor_walk_refusal(object_path, &e))?;
        // A folder that cannot be judged may hand down.
        if matches!(above, FolderAbove::Folder { hands: Ok(Hands { read: true, .. }) | Err(_), .. }) {
            return Ok(Tombstone::Fresh);
        }
        let Some(mark) = mark else { return Ok(Tombstone::Nothing) };
        let key = crate::replay_floor::tombstone_key(object_path);
        let held = self.store.get_attrs(&key).map_err(|e| store_fault(object_path, "read", &e))?;
        // A stored record without a mark is one that cannot be read.
        let held = (!held.is_empty()).then(|| held.get(crate::replay_floor::ATTR).unwrap_or(&serde_json::Value::Null));
        Ok(crate::replay_floor::left_by_delete(mark, held)
            .map_or(Tombstone::Fresh, |mark| Tombstone::Carried(mark.clone())))
    }

    /// Leave the tombstone of an object about to be deleted (ADR-0158 D4): its path may be re-created, and what was
    /// published below it stays held as it was. Written before anything is removed, so a fault refuses the delete;
    /// one left by a delete that then fails only withholds history.
    fn write_tombstone(&self, object_path: &str, attrs: &crate::store::Attrs) -> std::result::Result<(), InvokeError> {
        let mut t = crate::store::Attrs::new();
        match self.tombstone_for(object_path, attrs)? {
            Tombstone::Nothing => return Ok(()),
            Tombstone::Carried(mark) => {
                t.insert(crate::replay_floor::ATTR.to_string(), mark);
            }
            // A worker's bus cannot read the counter, so its fresh mark is `pending` and the parent dates it
            // after the run (ADR-0158 D11); one the worker neither reports nor names in a `mark` frame stays
            // `pending`, which withholds all.
            Tombstone::Fresh => self.stamp_prop_replay_floor(object_path, &mut t)?,
        }
        if t.is_empty() {
            return Err(InvokeError::Unavailable("the event sequence could not be read".to_string()));
        }
        self.store
            .put_attrs(&crate::replay_floor::tombstone_key(object_path), &t)
            .map_err(|e| store_fault(object_path, "write", &e))
    }

    /// The refusal a gate returns when [`nearest_marked_anchor`](Self::nearest_marked_anchor)
    /// errs: a `503`-class store fault with fixed text (no path or record content),
    /// plus one content-free `warn` carrying the escaped path.
    pub(super) fn anchor_walk_refusal(&self, object_path: &str, e: &AnchorWalkError) -> InvokeError {
        emit_fault_record(format!(
            "policy anchor walk failed closed for '{}': {e}",
            crate::egress::escape_field(object_path)
        ));
        InvokeError::Unavailable("the governing policy could not be resolved".to_string())
    }

    /// Resolve the **effective** object policy governing `object_path`, whose own
    /// stored attrs are `own_attrs` (ADR-0062, ADR-0226). The single resolution point every
    /// object-plane gate funnels through, so read/write/delete/list/subscribe all
    /// agree on who governs an object:
    ///
    /// 1. **Own policy wins.** If the object holds its own `$policy` (even an
    ///    explicit `{}`), it self-governs; the `owner` matcher resolves against its
    ///    own `$owner`. An unparseable own `$policy` resolves to deny-all
    ///    ([`PolicySource::Unresolvable`], restact#205).
    /// 2. **Else a marked anchor above governs** (folder rules on), supplying the whole
    ///    effective record, its `owner`/`prop:` matchers resolved against the anchor.
    /// 3. **Else** the owner alone writes and deletes. Reading is what the nearest ancestor
    ///    that stores a `$policy` hands down with `inherit: ["read"]`, plus the object's own
    ///    owner; with nothing handed down it is the owner's, or anyone's where nobody owns it.
    ///
    /// A store error or malformed record met above resolves to deny-all
    /// (`Unresolvable`), never to a farther ancestor or to step 3.
    pub(crate) fn effective_object_policy<'a>(
        &self,
        object_path: &str,
        own_attrs: &'a crate::store::Attrs,
    ) -> EffectivePolicy<'a> {
        self.effective_object_policy_checked(object_path, own_attrs)
            .unwrap_or_else(|_| EffectivePolicy::unresolvable(own_attrs))
    }

    /// [`effective_object_policy`](Self::effective_object_policy) that tells a store fault on the
    /// walk above (`Err`) from a malformed record (`Ok` with an unresolvable, deny-all policy):
    /// a store fault is the server's, a malformed record is data its owner controls.
    pub(crate) fn effective_object_policy_checked<'a>(
        &self,
        object_path: &str,
        own_attrs: &'a crate::store::Attrs,
    ) -> std::result::Result<EffectivePolicy<'a>, AnchorWalkError> {
        match self.resolve_policy(object_path, own_attrs) {
            Ok(effective) => Ok(effective),
            Err(e) => {
                // A malformed ancestor record denies and a store fault errs; neither ever
                // resolves to a default (restact#205).
                emit_fault_record(format!(
                    "policy anchor walk failed closed for '{}': {e}",
                    crate::egress::escape_field(object_path)
                ));
                match e {
                    AnchorWalkError::Store(_) => Err(e),
                    AnchorWalkError::Malformed(_) => Ok(EffectivePolicy::unresolvable(own_attrs)),
                }
            }
        }
    }

    /// The policy of `object_path`, with the lists an `inherited` in the deciding list stands for.
    fn resolve_policy<'a>(
        &self,
        object_path: &str,
        own_attrs: &'a crate::store::Attrs,
    ) -> std::result::Result<EffectivePolicy<'a>, AnchorWalkError> {
        let above = if own_attrs.contains_key("$policy") {
            Above::Nothing
        } else {
            self.walk_above(object_path, Seek::Holder, None)?
        };
        let mut effective = self.effective_object_policy_from(own_attrs, above);
        let own = effective.policy.read.contains(&Subject::Inherited);
        let holder = match (&effective.source, &effective.handed) {
            (PolicySource::SelfPolicy, _) => own.then_some(object_path),
            (PolicySource::Inherited(anchor), _) => own.then_some(anchor.as_str()),
            (PolicySource::Default, Some(handed)) => handed.takes_in().map(|_| handed.path.as_str()),
            (PolicySource::Default, None) | (PolicySource::Unresolvable, _) => None,
        };
        if let Some(holder) = holder {
            effective.above = self.lists_above(holder, None)?;
        }
        Ok(effective)
    }

    /// The `read` lists that `inherited` stands for in the list of the record at `path` (ADR-0062): the one from
    /// above, and where that holds `inherited` as well, the next above its own record. Each resolves on the record
    /// that holds it. For a path that stores no `$policy` these are the lists that decide who reads it.
    fn lists_above(
        &self,
        path: &str,
        mut visit: Option<&mut AncestorVisitor<'_>>,
    ) -> std::result::Result<Vec<HandDown>, AnchorWalkError> {
        let mut lists: Vec<HandDown> = Vec::new();
        let mut seek = Seek::Holder;
        loop {
            let from = lists.last().map_or(path, |l| l.path.as_str());
            let visitor: Option<&mut AncestorVisitor<'_>> = match visit.as_mut() {
                Some(v) => Some(&mut **v),
                None => None,
            };
            let found = match self.walk_above(from, seek, visitor)? {
                Above::Anchor((path, attrs)) => HandDown {
                    path,
                    owner: attrs.str_of("$owner").unwrap_or("anonymous").to_string(),
                    read: Some(crate::store::object_policy_from_attrs(&attrs).read),
                    list: None,
                    attrs,
                },
                Above::HandsDown(handed) if handed.read.is_none() => {
                    // It adds no reader. Who finds what is below it can still depend on what is above it.
                    if lists.is_empty() && visit.is_some() && handed.takes_in().is_some() {
                        self.lists_above(&handed.path, visit)?;
                    }
                    return Ok(lists);
                }
                Above::HandsDown(handed) => {
                    // The climb passed every ancestor and met no anchor.
                    seek = Seek::NearestHolder;
                    handed
                }
                Above::Nothing => return Ok(lists),
            };
            let goes_on = found.read.as_ref().is_some_and(|read| read.contains(&Subject::Inherited));
            lists.push(found);
            if !goes_on {
                return Ok(lists);
            }
        }
    }

    /// Whether `principal` is among the readers from above that `list`, held by the record at `path`, takes in.
    fn taken_in(
        &self,
        path: &str,
        list: &[Subject],
        principal: &Principal,
    ) -> std::result::Result<bool, AnchorWalkError> {
        Ok(list.contains(&Subject::Inherited) && self.lists_above(path, None)?.iter().any(|l| l.reads(principal)))
    }

    /// Whether the marked anchor at `anchor` lets `principal` read what it governs, so that a refusal may say so.
    fn anchor_lets_read(
        &self,
        object_path: &str,
        anchor: &str,
        attrs: &crate::store::Attrs,
        principal: &Principal,
    ) -> std::result::Result<bool, InvokeError> {
        // ADR-0136 D6: a non-string anchor `$owner` matches no caller (never "anonymous").
        let owner = acl_owner_of(attrs, None);
        let policy = crate::store::object_policy_from_attrs(attrs);
        if policy.allows_read_ctx(principal, &owner, Some(attrs)) {
            return Ok(true);
        }
        self.taken_in(anchor, &policy.read, principal).map_err(|e| self.anchor_walk_refusal(object_path, &e))
    }

    /// What the ancestors of `object_path` give an object that stores no `$policy`: a marked anchor anywhere above,
    /// else what the nearest ancestor that stores a `$policy` hands down. The read gate and the replay floor share it
    /// (ADR-0158 D5), so the two always agree about who decides and fail closed alike.
    fn walk_above(
        &self,
        object_path: &str,
        seek: Seek,
        visit: Option<&mut AncestorVisitor<'_>>,
    ) -> std::result::Result<Above, AnchorWalkError> {
        Ok(match self.climb(object_path, seek, None, visit)? {
            Climbed::Anchor(anchor) => Above::Anchor(anchor),
            // Judged only now: an anchor farther up decides whatever the nearer folder holds.
            Climbed::Nearest(Some((path, found))) => hand_down(path, found)?.map_or(Above::Nothing, Above::HandsDown),
            Climbed::Nearest(None) => Above::Nothing,
        })
    }

    /// Whether `principal` is answered for the object `own_attrs` without reading anything above it: with folder
    /// rules off nothing there takes from an object's signed-in owner, or adds to what they have (ADR-0226).
    pub(super) fn owner_needs_no_walk(&self, own_attrs: &crate::store::Attrs, principal: &Principal) -> bool {
        !self.policy_inheritance
            && !own_attrs.contains_key("$policy")
            && principal.subject.as_deref().is_some_and(|s| own_attrs.str_of("$owner") == Some(s))
    }

    /// [`effective_object_policy_checked`](Self::effective_object_policy_checked) for one `principal`'s request:
    /// right about what they may do, not about who else may read.
    fn policy_for_checked<'a>(
        &self,
        object_path: &str,
        own_attrs: &'a crate::store::Attrs,
        principal: &Principal,
    ) -> std::result::Result<EffectivePolicy<'a>, AnchorWalkError> {
        if self.owner_needs_no_walk(own_attrs, principal) {
            return Ok(self.effective_object_policy_from(own_attrs, Above::Nothing));
        }
        self.effective_object_policy_checked(object_path, own_attrs)
    }

    /// The policy a write or delete is judged by. Handed-down reading changes no such authority, so with folder
    /// rules off nothing above is read for an absent object, its signed-in owner or a writer the defaults admit.
    pub(crate) fn write_policy_checked<'a>(
        &self,
        object_path: &str,
        own_attrs: &'a crate::store::Attrs,
        principal: &Principal,
    ) -> std::result::Result<EffectivePolicy<'a>, AnchorWalkError> {
        if !self.policy_inheritance && !own_attrs.contains_key("$policy") {
            let mut own = self.effective_object_policy_from(own_attrs, Above::Nothing);
            if own_attrs.is_empty() || self.owner_needs_no_walk(own_attrs, principal) {
                return Ok(own);
            }
            // The default lists admit this caller whatever is above; only who reads could differ there.
            if own.allows_write(principal) {
                own.unwalked = Some(Box::new((self.clone(), object_path.to_string())));
                return Ok(own);
            }
        }
        self.policy_for_checked(object_path, own_attrs, principal)
    }

    /// [`write_policy_checked`](Self::write_policy_checked), deny-all where it cannot tell.
    pub(crate) fn write_policy<'a>(
        &self,
        object_path: &str,
        own_attrs: &'a crate::store::Attrs,
        principal: &Principal,
    ) -> EffectivePolicy<'a> {
        self.write_policy_checked(object_path, own_attrs, principal)
            .unwrap_or_else(|_| EffectivePolicy::unresolvable(own_attrs))
    }

    /// The policy over what the caller already found above, so a fallible caller decides what a
    /// walk error means. `above` is not consulted where `own_attrs` holds a `$policy`.
    fn effective_object_policy_from<'a>(
        &self,
        own_attrs: &'a crate::store::Attrs,
        above: Above,
    ) -> EffectivePolicy<'a> {
        // ADR-0136 D6: a non-string own `$owner` is a corrupt record, not "anonymous" (one above
        // is refused by the walk before it gets here).
        if own_attrs.get("$owner").is_some_and(|v| !v.is_string()) {
            return EffectivePolicy::unresolvable(own_attrs);
        }
        if let Some(raw) = own_attrs.get("$policy") {
            // restact#205: an unparseable own `$policy` denies (ADR-0062, "Fail-closed
            // resolution"); it never takes a default. A non-string one is unparseable (D6).
            let Some(stored) = raw.as_str().and_then(crate::store::parse_object_policy) else {
                return EffectivePolicy::unresolvable(own_attrs);
            };
            let owner = own_attrs.str_of("$owner").unwrap_or("anonymous");
            return EffectivePolicy {
                policy: stored.to_policy(),
                list: stored.list_subjects(),
                owner: std::borrow::Cow::Borrowed(owner),
                ctx_attrs: CtxAttrs::Own(own_attrs),
                handed: None,
                above: Vec::new(),
                unwalked: None,
                source: PolicySource::SelfPolicy,
            };
        }
        let handed = match above {
            Above::Anchor((anchor, a_attrs)) => {
                let owner = a_attrs.str_of("$owner").map(String::from).unwrap_or_else(|| "anonymous".to_string());
                // The walk took it for an anchor, so it parses; one that did not would admit its owner alone.
                let stored = a_attrs.str_of("$policy").and_then(crate::store::parse_object_policy).unwrap_or_default();
                return EffectivePolicy {
                    policy: stored.to_policy(),
                    list: stored.list_subjects(),
                    owner: std::borrow::Cow::Owned(owner),
                    ctx_attrs: CtxAttrs::Anchor(a_attrs),
                    handed: None,
                    above: Vec::new(),
                    unwalked: None,
                    source: PolicySource::Inherited(anchor),
                };
            }
            Above::HandsDown(handed) => Some(handed),
            Above::Nothing => None,
        };
        let owner = own_attrs.str_of("$owner").unwrap_or("anonymous");
        EffectivePolicy {
            policy: crate::policy::ObjectPolicy::unwritten(owner),
            list: None,
            owner: std::borrow::Cow::Borrowed(owner),
            ctx_attrs: CtxAttrs::Own(own_attrs),
            handed,
            above: Vec::new(),
            unwalked: None,
            source: PolicySource::Default,
        }
    }

    /// Object-level read decision (ADR-0031 baseline, ADR-0062 resolution): the
    /// effective `$policy.read` for `object_path` (own, inherited, or default)
    /// admits `principal`. Replaces the former per-attrs-only helper so every
    /// read gate honors a governing anchor. `attrs` is the object's own attribute
    /// map (the buffer, for a capability read); ancestors are read from the store.
    /// `Err` is a store fault on the governing-policy walk (`Unavailable`), never a denial. A
    /// malformed policy record still denies (`Ok(false)`).
    pub(crate) fn object_read_allowed_checked(
        &self,
        object_path: &str,
        attrs: &crate::store::Attrs,
        principal: &Principal,
    ) -> std::result::Result<bool, InvokeError> {
        self.object_read_gate(object_path, attrs, principal).map(|(allowed, _)| allowed)
    }

    /// [`object_read_allowed_checked`](Self::object_read_allowed_checked) that also hands back the
    /// effective policy it decided on, so a caller that needs further decisions on the same object
    /// does not walk the anchors again.
    pub(crate) fn object_read_gate<'a>(
        &self,
        object_path: &str,
        attrs: &'a crate::store::Attrs,
        principal: &Principal,
    ) -> std::result::Result<(bool, EffectivePolicy<'a>), InvokeError> {
        // ADR-0100 D4: `restact.policy` — the data-plane arm's object-
        // level `$policy.read` decision.
        let span = crate::telemetry::facade::policy_span();
        let _entered = span.enter();
        let eff = match self.policy_for_checked(object_path, attrs, principal) {
            Ok(eff) => eff,
            Err(_) => {
                crate::telemetry::facade::record_policy_deny(&span, crate::telemetry::facade::PolicyDenyReason::Policy);
                return Err(InvokeError::Unavailable(crate::wasm_exec::POLICY_UNRESOLVED_DETAIL.to_string()));
            }
        };
        let allowed = eff.allows_read(principal);
        if allowed {
            crate::telemetry::facade::record_policy_allow(&span);
        } else {
            crate::telemetry::facade::record_policy_deny(&span, crate::telemetry::facade::PolicyDenyReason::Policy);
        }
        Ok((allowed, eff))
    }

    /// restact#205: did a denial of `path` come from the store failing (own record
    /// unreadable, or an unresolvable governing policy) rather than a policy decision?
    pub(crate) fn object_governance_fault(&self, path: &str) -> bool {
        if !is_addressable_object_path(path) {
            return false;
        }
        match self.store.get_attrs(path) {
            Err(_) => true,
            Ok(attrs) if attrs.is_empty() => false,
            Ok(attrs) => matches!(self.effective_object_policy(path, &attrs).source, PolicySource::Unresolvable),
        }
    }

    /// ADR-0083 half 1 disclosure filter: would `principal` be able to read `path`
    /// DIRECTLY right now — i.e. would a `GET /act/<path>` by `principal` return `200`
    /// rather than `404`? That is exactly "exists" (`attrs` non-empty) AND the
    /// object-level read gate ([`object_read_allowed_checked`](Self::object_read_allowed_checked)),
    /// the same two conditions [`read_object_from_attrs`](Self::read_object_from_attrs)
    /// requires before it returns `Some` (even an empty `{}` representation) instead
    /// of `None`. Deliberately NOT per-property: the read-set header discloses PATHS,
    /// not property values, so "could read the object" is the right grain — a caller
    /// who could read at least the (possibly empty) representation is a caller the
    /// path is not hidden from. Always evaluated fresh against CURRENT store state
    /// (a read-set entry describes a dependency to invalidate on, not a value to
    /// reveal, so re-checking at emission time — rather than snapshotting the gate
    /// outcome mid-invocation — is both simpler and the more current answer).
    pub(crate) fn object_directly_readable(&self, path: &str, principal: &Principal) -> bool {
        self.object_directly_readable_checked(path, principal).unwrap_or(false)
    }

    /// Whether the hook at `route`, owned by `owner`, is skipped for an object at its pattern that stores no
    /// `$policy` and is somebody else's: the read gate that fires it (ADR-0035), asked before any write. A pattern
    /// with a wildcard is judged on an object below its literal part, one without on its stored object if there
    /// is one. A fault answers yes.
    pub(crate) fn hook_reader_gap(&self, route: &str, owner: &str) -> bool {
        let route = crate::registry::canonical_route(route);
        let (pattern, _) = split_route(&route);
        let below = pattern.is_empty() || crate::registry::has_wild_segment(pattern);
        let path = if below {
            crate::registry::concrete_ancestor(&route).map_or_else(|| "_".to_string(), |p| format!("{p}/_"))
        } else {
            pattern.to_string()
        };
        let hook = registrant_principal(owner);
        let readable = self.registry.judged(|| -> Option<bool> {
            let mut attrs = if below { crate::store::Attrs::new() } else { self.store.get_attrs(&path).ok()? };
            if attrs.is_empty() {
                attrs.insert("$owner".to_string(), crate::store::UNMATCHABLE_OWNER.into());
            }
            let allowed = self.policy_for_checked(&path, &attrs, &hook).ok()?.allows_read(&hook);
            Some(allowed)
        });
        !matches!(readable, Ok(Some(true)))
    }

    /// [`object_directly_readable`](Self::object_directly_readable) that reports a store fault
    /// from this one read: `Err` is `Unavailable` (the record, or a governing policy that cannot
    /// be resolved), never `Ok(false)` (restact#1082).
    pub(crate) fn object_directly_readable_checked(
        &self,
        path: &str,
        principal: &Principal,
    ) -> std::result::Result<bool, InvokeError> {
        self.object_admits(path, principal).map(|admits| admits.reads)
    }

    /// Whether `principal` may read `path` and, where they may, whether they may list it too, from one read and one
    /// walk. `Err` as for [`Self::object_directly_readable_checked`].
    fn object_admits(&self, path: &str, principal: &Principal) -> std::result::Result<Admits, InvokeError> {
        self.registry.judged(|| -> std::result::Result<_, InvokeError> {
            if !is_addressable_object_path(path) {
                return Ok(Admits::default());
            }
            let attrs = self.store.get_attrs(path).map_err(|e| store_fault(path, "read", &e))?;
            if attrs.is_empty() {
                return Ok(Admits::default());
            }
            // One walk decides both the answer and whether it was a fault, so a one-shot ancestor
            // error cannot read as a denial. The same `restact.policy` span as object_read_allowed_checked.
            let span = crate::telemetry::facade::policy_span();
            let _entered = span.enter();
            let eff = self
                .policy_for_checked(path, &attrs, principal)
                .unwrap_or_else(|_| EffectivePolicy::unresolvable(&attrs));
            if matches!(eff.source, PolicySource::Unresolvable) {
                crate::telemetry::facade::record_policy_deny(&span, crate::telemetry::facade::PolicyDenyReason::Policy);
                return Err(InvokeError::Unavailable("the governing policy could not be resolved".to_string()));
            }
            let allowed = eff.allows_read(principal);
            if allowed {
                crate::telemetry::facade::record_policy_allow(&span);
            } else {
                crate::telemetry::facade::record_policy_deny(&span, crate::telemetry::facade::PolicyDenyReason::Policy);
            }
            Ok(Admits { reads: allowed, lists: allowed && eff.lists(principal) != Some(false) })
        })?
    }

    /// May `principal` write the existing object at `path` as a data-plane write would: the
    /// effective `$policy.write` (own, inherited or default), unless the write is decided as a creation, and never a
    /// path-confined credential, which is read-only. `Ok(false)` for an absent object (nothing to
    /// write to; creation has its own gate). `Err` is a store fault or a governance walk that
    /// failed closed (`Unavailable`), never a denial. The deploy gate asks this of an owner.
    pub(crate) fn object_write_allowed_checked(
        &self,
        path: &str,
        principal: &Principal,
    ) -> std::result::Result<bool, InvokeError> {
        if !is_addressable_object_path(path) {
            return Ok(false);
        }
        let attrs = self.store.get_attrs(path).map_err(|e| store_fault(path, "read", &e))?;
        if attrs.is_empty() {
            return Ok(false);
        }
        self.object_write_allowed_over(path, &attrs, principal)
    }

    /// [`Self::object_write_allowed_checked`] over an existing object's row that the caller already holds.
    fn object_write_allowed_over(
        &self,
        path: &str,
        attrs: &crate::store::Attrs,
        principal: &Principal,
    ) -> std::result::Result<bool, InvokeError> {
        if principal.sub_scope.is_some() {
            return Ok(false);
        }
        let eff = self
            .write_policy_checked(path, attrs, principal)
            .map_err(|_| InvokeError::Unavailable("the governing policy could not be resolved".to_string()))?;
        eff.require_resolved()?;
        Ok(data_member_object_grant(attrs, Some(&eff), principal, &mut None))
    }

    /// The `readers:<path>` resolver (ADR-0108 D7): may exactly `principal` read
    /// the object at `path` right now? Store reads are fresh per call, shared
    /// only within one listing batch, shape chunk or read. A failed read of the object's
    /// record, of any record on the walk above it, or a read a reset's clear or wipe overlaps, is `Unknown`.
    /// A stored `$policy` that is present but malformed (on the object or an ancestor the walk
    /// visits) refuses, since a retry does not clear it. Both write one `warn` line
    /// carrying only `path` (the verb policy's own named object, no caller identity).
    /// Neither falls through to a default.
    pub(crate) fn readers_can_read(&self, path: &str, principal: &Principal) -> Decision {
        if !is_addressable_object_path(path) {
            return Decision::Refuses;
        }
        if let Some(scope) = principal.sub_scope.as_ref() {
            if !crate::sub_tokens::in_scope(path, &scope.prefix) {
                return Decision::Refuses;
            }
        }
        let warn = |e: &str| {
            tracing::warn!(
                "object store error while resolving a readers: matcher for '{}': {e}",
                crate::egress::escape_field(path)
            );
        };
        self.registry
            .judged(|| {
                let attrs = match self.store.get_attrs(path) {
                    Ok(a) => a,
                    Err(e) => {
                        warn(&e.to_string());
                        return Decision::Unknown;
                    }
                };
                if attrs.is_empty() {
                    return Decision::Refuses;
                }
                if let Some(raw) = attrs.get("$policy") {
                    if !raw.as_str().is_some_and(crate::store::object_policy_parseable) {
                        warn("the object's stored $policy is malformed");
                        return Decision::Refuses;
                    }
                }
                if self.owner_needs_no_walk(&attrs, principal) {
                    return self.effective_object_policy_from(&attrs, Above::Nothing).allows_read(principal).into();
                }
                match self.resolve_policy(path, &attrs) {
                    Ok(effective) => effective.allows_read(principal).into(),
                    Err(e) => {
                        warn(&e.to_string());
                        match e {
                            AnchorWalkError::Store(_) => Decision::Unknown,
                            AnchorWalkError::Malformed(_) => Decision::Refuses,
                        }
                    }
                }
            })
            .unwrap_or(Decision::Unknown)
    }

    /// A gate ahead of a write refused it. A caller who cannot read the stored row is told what the same
    /// write is told with nothing stored: `not-found` for a write that never creates, and past the depth limit, which a
    /// creating write meets before any gate, the limit (ADR-0028). Everything else stands, as does a store
    /// fault told to the row's recorded owner: their object is not new and the fault may pass.
    pub(crate) fn hidden_gate_refusal(
        &self,
        object_path: &str,
        current: &crate::store::Attrs,
        principal: &Principal,
        never_creates: bool,
        refused: InvokeError,
    ) -> InvokeError {
        let reshaped = match &refused {
            InvokeError::Unavailable(_) if is_recorded_owner(current, principal) => false,
            InvokeError::Forbidden(_) | InvokeError::PropertyForbidden(_) if never_creates => true,
            InvokeError::NotFound
            | InvokeError::Forbidden(_)
            | InvokeError::PropertyForbidden(_)
            | InvokeError::Unavailable(_) => !never_creates && past_new_object_depth(object_path),
            _ => false,
        };
        // The policy is resolved only for a refusal that could change, so no other write reads more.
        if !reshaped || current.is_empty() || self.write_policy(object_path, current, principal).allows_read(principal)
        {
            return refused;
        }
        if never_creates {
            InvokeError::NotFound
        } else {
            InvokeError::BadRequest(new_object_depth_detail())
        }
    }

    /// A write refused for authority on an EXISTING object the caller may not read is answered
    /// exactly as the same write is at that path with nothing stored
    /// ([`Self::hidden_answer`]). A reader who may not write keeps the honest `Forbidden`.
    /// Decided inside the check that refuses; `hidden` gives that answer, or marks it ([`MetHidden::refuse`]).
    pub(super) fn hide_unreadable(
        &self,
        effective: &EffectivePolicy<'_>,
        current: &crate::store::Attrs,
        principal: &Principal,
        err: InvokeError,
        hidden: impl FnOnce() -> InvokeError,
    ) -> InvokeError {
        let unreadable = !current.is_empty() && !effective.allows_read(principal);
        if matches!(err, InvokeError::Forbidden(_) | InvokeError::PropertyForbidden(_)) && unreadable {
            hidden()
        } else {
            err
        }
    }

    /// May `who` publish to `topic`? The one decision for every verb's event, on the record stored now
    /// (ADR-0223 D2 to D8). `creating` says the frame is creating the object and has not stored it. `Ok(true)`
    /// says nothing was stored, so an event that waits for the commit is judged again after it.
    pub(crate) fn check_publish(
        &self,
        topic: &str,
        who: &Publishing,
        creating: bool,
    ) -> std::result::Result<bool, InvokeError> {
        let span = crate::telemetry::facade::policy_span();
        let _entered = span.enter();
        let verdict = self
            .store
            .get_attrs(topic)
            .map_err(|e| store_fault(topic, "read", &e))
            .and_then(|attrs| self.publish_verdict(topic, &attrs, who, creating).map(|()| attrs.is_empty()));
        match &verdict {
            Ok(_) => crate::telemetry::facade::record_policy_allow(&span),
            Err(_) => {
                crate::telemetry::facade::record_policy_deny(&span, crate::telemetry::facade::PolicyDenyReason::Policy)
            }
        }
        verdict
    }

    /// [`Self::check_publish`] over `attrs`, the record at `topic`, or an empty one.
    fn publish_verdict(
        &self,
        topic: &str,
        attrs: &crate::store::Attrs,
        who: &Publishing,
        creating: bool,
    ) -> std::result::Result<(), InvokeError> {
        let unreadable = || InvokeError::Unavailable("the governing policy could not be resolved".to_string());
        let effective = self.effective_object_policy_checked(topic, attrs).map_err(|_| unreadable())?;
        let list = effective.publish_list().map_err(|_| unreadable())?;
        let list = list.as_ref().unwrap_or(&self.publish_default);
        // With nothing stored and no anchor the path has no owner, unless this frame is creating it (ADR-0223 D6).
        let ownerless = attrs.is_empty() && matches!(effective.source, PolicySource::Default);
        let owner: &str = match (ownerless, creating) {
            (false, _) => &effective.owner,
            (true, true) => who.principal.label(),
            (true, false) => crate::store::UNMATCHABLE_OWNER,
        };
        if list.admits(who, owner, Some(&effective.ctx_attrs)) {
            return Ok(());
        }
        let refused = InvokeError::Forbidden("may not publish to this topic".to_string());
        if attrs.is_empty() {
            return Err(if effective.allows_read(&who.principal) { refused } else { InvokeError::NotFound });
        }
        // A non-reader is answered as the same publish with nothing stored would be (ADR-0223 D8).
        Err(self.hide_unreadable(&effective, attrs, &who.principal, refused, || {
            match self.publish_verdict(topic, &crate::store::Attrs::new(), who, false) {
                Ok(()) => InvokeError::NotFound,
                Err(e) => e,
            }
        }))
    }

    /// Creation-admission gate for a governed tree (ADR-0062 rule 5), extended by
    /// ADR-0085's governed-creation gate: a FIRST write (object creation) at a
    /// path under a marked anchor requires that anchor's `write` policy to admit
    /// the writer, BEFORE first-writer-owns assigns `$owner`. `current` is the
    /// object's pre-merge attrs (empty on a first write).
    /// `incoming_has_policy` is whether the creating write's OWN incoming attrs
    /// (not `current`) contain a `$policy` key — the self-anchoring test ADR-0085
    /// adds; a verb can never write `$policy` (ADR-0062 R2), so a verb-tier
    /// call site passes `false` — except a `set-at` that CREATES a secrets-mount
    /// object, whose host-written birth `$policy` makes it `true` (and a buffered
    /// verb write never creates one at all: it is refused at commit).
    ///
    /// A no-op — `Ok(())` — unless `current` is [`decided_as_creation`]. When NO
    /// marked anchor governs the path, a path with nothing stored is first asked
    /// of `RESTACT_CREATION_ALLOW` (ADR-0085 D8). Then: with `RESTACT_GOVERNED_CREATION` off (the
    /// default), today's ungated first-writer-owns, byte-identical to before
    /// ADR-0085; when on, admitted only if `incoming_has_policy` (self-anchoring),
    /// else refused `403` (branch 3, ADR-0085 D1/D5 — no anchor exists to mirror
    /// a 404 against, so the refusal is a plain Forbidden, never NotFound).
    ///
    /// Under a marked anchor (rule 5, unaffected by the flag either way): a
    /// denial is **absent-indistinguishable from the read side**: a writer the
    /// anchor also denies READ gets `NotFound` (the same 404 a GET would yield,
    /// no existence/governance oracle); a writer who may read but not write gets
    /// an honest `Forbidden`.
    pub(crate) fn check_creation_gate(
        &self,
        object_path: &str,
        current: &crate::store::Attrs,
        principal: &Principal,
        incoming_has_policy: bool,
    ) -> std::result::Result<(), InvokeError> {
        self.creation_gate_anchor(object_path, current, principal, incoming_has_policy, false).map(drop)
    }

    /// [`check_creation_gate`](Self::check_creation_gate), answering the marked anchor it decided
    /// against (`None` where no anchor governs, and for a write not decided as a creation, which it does not
    /// walk) and, for a creation the ancestor-creation guard covers, the parents below it with nothing stored.
    ///
    /// `server_write` is the server's own write (a startup seed, a host-managed row), which the creation list is not
    /// asked about (ADR-0085 D8). A request or a verb frame never passes it.
    pub(crate) fn creation_gate_anchor(
        &self,
        object_path: &str,
        current: &crate::store::Attrs,
        principal: &Principal,
        incoming_has_policy: bool,
        server_write: bool,
    ) -> std::result::Result<(Option<String>, Vec<String>), InvokeError> {
        // An existing object's writes are gated by the ordinary write path.
        if !decided_as_creation(current) {
            return Ok((None, Vec::new()));
        }
        // Read off the walk the gate makes anyway (ADR-0209).
        let births = current.is_empty() && self.ancestry_guard.is_on();
        let mut missing = Vec::new();
        let mut visit = |parent: &str, attrs: &crate::store::Attrs| {
            if births && attrs.is_empty() {
                missing.push(parent.to_string());
            }
        };
        let anchor = self
            .walk_governing_ancestors(object_path, Some(&mut visit))
            .map_err(|e| self.anchor_walk_refusal(object_path, &e))?;
        let Some((anchor, a_attrs)) = anchor else {
            // ADR-0085 D8: asked only where nothing is stored, so an ownerless stored object is no creation.
            if current.is_empty() && !server_write && !allow_list_admits(self.creation_allow.as_deref(), principal) {
                return Err(InvokeError::Forbidden(format!(
                    "creating '{object_path}' is limited to the accounts the operator allows (RESTACT_CREATION_ALLOW)"
                )));
            }
            // Ungoverned: today's first-writer-owns, UNLESS the governed-creation
            // gate (ADR-0085) is on and the creating write doesn't self-anchor.
            if self.governed_creation && !incoming_has_policy {
                return Err(InvokeError::Forbidden(format!(
                    "creating '{object_path}' requires a governing anchor or a \
                     '$policy' in the creating write"
                )));
            }
            return Ok((None, missing));
        };
        // ADR-0136 D6: a non-string anchor `$owner` matches no caller (never "anonymous").
        let owner = acl_owner_of(&a_attrs, None);
        let policy = crate::store::object_policy_from_attrs(&a_attrs);
        if policy.allows_write_ctx(principal, &owner, Some(&a_attrs)) {
            return Ok((Some(anchor), missing));
        }
        // Denied. Mirror the read gate's oracle-avoidance: if the writer also may
        // not READ under the anchor, return NotFound (indistinguishable from an
        // empty namespace); otherwise a truthful Forbidden.
        if self.anchor_lets_read(object_path, &anchor, &a_attrs, principal)? {
            Err(InvokeError::Forbidden(format!("may not create objects under governed prefix '{anchor}'")))
        } else {
            Err(InvokeError::NotFound)
        }
    }

    /// May `principal` set the `$policy` of the object whose stored attrs are `own` (empty for a
    /// creating write), and so read it back: the owner of the nearest marked anchor strictly above
    /// it, alone, whether or not the object is itself a marked anchor (ADR-0062 Q3, ADR-0200); else
    /// the object's own owner. A creating write at an ungoverned path is the creator's. The marker
    /// on the object's own record does not enter the decision. The one decision behind every
    /// `$policy` write and the readback.
    pub(crate) fn may_set_policy(
        &self,
        object_path: &str,
        own: &crate::store::Attrs,
        principal: &Principal,
    ) -> std::result::Result<bool, InvokeError> {
        match self.nearest_marked_anchor(object_path).map_err(|e| self.anchor_walk_refusal(object_path, &e))? {
            Some((_, a_attrs)) => Ok(owns(principal, &a_attrs)),
            None => Ok(own.is_empty() || owns(principal, own)),
        }
    }

    /// The write-side use of [`may_set_policy`](Self::may_set_policy): `Ok(true)` (the caller then skips
    /// `check_object_write`'s own-owner fallback) or the `Forbidden` refusal, which the write paths
    /// answer as absent to a caller who may not read.
    pub(crate) fn authorize_policy_write(
        &self,
        object_path: &str,
        own: &crate::store::Attrs,
        principal: &Principal,
    ) -> std::result::Result<bool, InvokeError> {
        if self.may_set_policy(object_path, own, principal)? {
            return Ok(true);
        }
        let detail = match self.nearest_marked_anchor(object_path) {
            // The anchor is named only to a caller its read admits (as check_creation_gate does), so the
            // refusal never names an anchor the caller cannot see.
            Ok(Some((anchor, a_attrs))) => {
                if self.anchor_lets_read(object_path, &anchor, &a_attrs, principal)? {
                    format!("writing '$policy' on '{object_path}' requires the owner of governing anchor '{anchor}'")
                } else {
                    format!("writing '$policy' on '{object_path}' requires the owner of its governing anchor")
                }
            }
            _ => format!("writing '$policy' on '{object_path}' requires its owner"),
        };
        Err(InvokeError::Forbidden(detail))
    }
}

/// The host-internal `Refused` code for a malformed `If-Match` / `If-None-Match`;
/// the data plane answers it `400 invalid-input` (it is not a reserved code).
pub(crate) const MALFORMED_PRECONDITION: &str = "malformed-precondition";

/// The outcome of a `seal`.
pub(crate) struct Sealed {
    /// Whether this seal created the reference. The edge answers `200` either way.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) created: bool,
    pub(crate) version: String,
}

/// The one `ifVersion` refusal. It never states the current version.
const VERSION_MISMATCH: &str = "the reference's version is not the one 'ifVersion' names, or you may not read it";

/// `ifVersion` against the reference's stored `version`, as strings; `"0"` names a reference that has none, an absent
/// one too. A caller who may not read the reference is refused without the comparison.
fn check_if_version(
    if_version: Option<&str>,
    stored: Option<&str>,
    readable: bool,
) -> std::result::Result<(), InvokeError> {
    match if_version {
        Some(want) if !readable || want != stored.unwrap_or("0") => {
            Err(InvokeError::PreconditionFailed(VERSION_MISMATCH.into()))
        }
        _ => Ok(()),
    }
}

/// The preconditions of a `DELETE` of a secrets-mount slot, which has no ETag: `If-None-Match: *` refuses a slot that
/// `exists` (`412`); a malformed header, any `If-Match`, or a tag-list `If-None-Match` is refused `400`. Called only
/// after the caller's authority is established.
fn check_mount_preconditions(
    object_path: &str,
    pre: &crate::Preconditions,
    exists: bool,
) -> std::result::Result<(), InvokeError> {
    let refuse = |detail: String| InvokeError::Refused { code: MALFORMED_PRECONDITION.into(), detail };
    if let Some(e) = pre.refusal() {
        return Err(e);
    }
    if pre.if_match.is_some() || (pre.if_none_match.is_some() && !pre.is_create_only()) {
        return Err(refuse("a secrets mount value has no ETag: only 'If-None-Match: *' is supported".into()));
    }
    if pre.is_create_only() && exists {
        return Err(InvokeError::PreconditionFailed(format!(
            "If-None-Match: * refused, /act/{object_path} already exists"
        )));
    }
    Ok(())
}

/// What a bound write is told, from the stored snapshot.
pub(super) enum BoundDecision {
    /// The property is `shared`-scoped.
    Shared,
    Object,
    /// The caller may not read the object, and an empty path would take the write's authority: there is
    /// nothing to write, but the admission rules still answer.
    Hidden,
}

/// A request's precondition, as the check the same request would run against an object with
/// nothing stored (the answer a hidden object is given instead of its own outcome).
pub(crate) type FreePre<'a> = Option<&'a dyn Fn(&crate::store::Attrs) -> std::result::Result<(), InvokeError>>;

/// An atomic write precondition (ADR-0061 CAS), evaluated inside the object's write
/// lock so the check and the write it guards are one compare-and-swap.
pub(crate) enum WritePrecondition {
    /// An `If-Match` given as a raw header string, used by the budget ledger's
    /// own conditional writes: the object's tag (`ExecCtx::current_etag`, ADR-0148)
    /// must satisfy `want` (a `*`, or a comma-list of validators, RFC 9110
    /// 13.1.1). An absent (or read-denied) object satisfies no validator and
    /// gives `PreconditionFailed`. No HTTP request reaches this variant; the
    /// data plane uses `Http`.
    IfMatch(String),
    /// The data-plane `If-Match` / `If-None-Match` pair on a write (RFC 9110
    /// 13.1.1, 13.1.2). Unlike `IfMatch` above it is evaluated
    /// AFTER the write authorization gates (RFC 9110 13.2.1), so a caller who may
    /// read an object but not write it gets `403`, never a `412` that would reveal
    /// whether its state matched. A caller who may not read an existing object gets
    /// what a path with nothing stored gives, this precondition's outcome against
    /// nothing included.
    /// `If-Match` runs first, then `If-None-Match`.
    Http(crate::Preconditions),
    /// Verb-tier compare-and-swap (`set-at-if`, `update-at-if`): property `compare`'s current
    /// committed value (as `get-at` returns) must equal `expected` (`None` = the property is
    /// currently absent). It need not be the property written; `called` names the function.
    Cas { compare: String, expected: Option<serde_json::Value>, called: &'static str },
}

/// The refusal of an unmet compare-and-swap.
fn cas_unmet(called: &str, compare: &str, object_path: &str) -> InvokeError {
    InvokeError::PreconditionFailed(format!(
        "{called}: property '{compare}' of /act/{object_path} did not match the expected value"
    ))
}

/// The source of an object's effective policy (ADR-0062), reported through
/// `?meta=policy`'s additive `source` field for auditability.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PolicySource {
    /// The object's own stored `$policy` governs.
    SelfPolicy,
    /// No applicable stored policy → the global default governs.
    Default,
    /// Inherited from the marked ancestor anchor at this path.
    Inherited(String),
    /// Governance cannot be resolved (restact#205): an ancestor record could not
    /// be read or is malformed, or the object's own `$policy` is unparseable.
    /// The effective policy is deny-all.
    Unresolvable,
}

/// The record a policy's `prop:` matchers read: the object's own, or the anchor's, shared with the walk.
enum CtxAttrs<'a> {
    Own(&'a crate::store::Attrs),
    Anchor(std::rc::Rc<crate::store::Attrs>),
}

impl std::ops::Deref for CtxAttrs<'_> {
    type Target = crate::store::Attrs;

    fn deref(&self) -> &Self::Target {
        match self {
            CtxAttrs::Own(attrs) => attrs,
            CtxAttrs::Anchor(attrs) => attrs,
        }
    }
}

/// The record that governs an object cannot be read, so nothing it would say is in force.
struct UnreadablePolicy;

/// The effective object policy for a path (ADR-0062): the record that governs
/// plus the identity its `owner`/`prop:` matchers resolve against (the object's
/// own for a self/default policy, the ANCHOR's for an inherited one). Borrows the
/// object's own attrs in the common (self/default) case — no allocation beyond
/// the parsed [`ObjectPolicy`] every gate already built — and shares the anchor's
/// record only when a policy is actually inherited.
pub(crate) struct EffectivePolicy<'a> {
    policy: crate::policy::ObjectPolicy,
    /// The governing record's own `list` (ADR-0228), `None` where listing follows reading.
    list: Option<Vec<Subject>>,
    owner: std::borrow::Cow<'a, str>,
    ctx_attrs: CtxAttrs<'a>,
    /// What a folder above hands down; its lists replace `policy.read` and `list`, never write or delete.
    handed: Option<HandDown>,
    /// The lists an `inherited` in the deciding list stands for; each adds readers or finders, never writers.
    above: Vec<HandDown>,
    /// Set where the walk above was not made: `read` is not known here, and asking makes the walk.
    unwalked: Option<Box<(ExecCtx, String)>>,
    pub source: PolicySource,
}

impl<'a> EffectivePolicy<'a> {
    /// The governing record's `publish` list (ADR-0223 D6): the own `$policy` or the anchor's, taken whole.
    /// `Ok(None)` leaves the host default in force; an unreadable record leaves nothing in force.
    fn publish_list(&self) -> Result<Option<crate::policy::PublishList>, UnreadablePolicy> {
        match self.source {
            PolicySource::SelfPolicy | PolicySource::Inherited(_) => self
                .ctx_attrs
                .str_of("$policy")
                .and_then(crate::store::parse_object_policy)
                .map(|record| record.publish)
                .ok_or(UnreadablePolicy),
            PolicySource::Default => Ok(None),
            PolicySource::Unresolvable => Err(UnreadablePolicy),
        }
    }

    /// The deny-all outcome (restact#205): empty `read`/`write`/`delete` lists admit
    /// no one, so a store fault or corrupt record fails closed.
    fn unresolvable(own_attrs: &'a crate::store::Attrs) -> Self {
        Self {
            policy: crate::policy::ObjectPolicy { read: Vec::new(), write: Vec::new(), delete: Vec::new() },
            list: None,
            owner: std::borrow::Cow::Borrowed("anonymous"),
            ctx_attrs: CtxAttrs::Own(own_attrs),
            handed: None,
            above: Vec::new(),
            unwalked: None,
            source: PolicySource::Unresolvable,
        }
    }
}

impl EffectivePolicy<'_> {
    /// The `read` matchers as atoms, resolved against the record that supplied them.
    fn read_atoms(&self) -> Vec<crate::policy::ReadAtom> {
        // Nobody, where `read` is not known.
        if self.unwalked.is_some() {
            return Vec::new();
        }
        let mut all = match self.handed_read() {
            None => crate::policy::read_atoms(&self.policy.read, &self.owner, Some(&self.ctx_attrs)),
            Some((handed, read)) => crate::policy::read_atoms(read, &handed.owner, Some(&handed.attrs)),
        };
        // The object's own signed-in owner reads it whatever the folder lists.
        if self.handed_read().is_some() && self.owner != "anonymous" {
            all.push(crate::policy::ReadAtom::Sub(self.owner.to_string()));
        }
        all.extend(self.read_above().iter().flat_map(HandDown::read_atoms));
        all
    }

    /// The list that decides who finds the object as atoms; `None` where listing follows reading.
    fn list_atoms(&self) -> Option<Vec<crate::policy::ReadAtom>> {
        let Some(handed) = &self.handed else {
            let list = self.list.as_deref()?;
            return Some(crate::policy::read_atoms(list, &self.owner, Some(&self.ctx_attrs)));
        };
        let list = handed.list.as_deref()?;
        let mut atoms = crate::policy::read_atoms(list, &handed.owner, Some(&handed.attrs));
        if self.owner != "anonymous" {
            atoms.push(crate::policy::ReadAtom::Sub(self.owner.to_string()));
        }
        atoms.extend(self.above_for(list).iter().flat_map(HandDown::read_atoms));
        Some(atoms)
    }

    /// The read list, and the `list` where one decides, as the set an `onDelete` carries (ADR-0159 D1, ADR-0228).
    pub(crate) fn pre_delete_read(&self) -> crate::policy::PreDeleteRead {
        crate::policy::PreDeleteRead::from_atoms(self.read_atoms()).with_list(self.list_atoms())
    }

    /// restact#205: an unresolvable governing policy is a store fault, so a write
    /// or delete answers `503` rather than the deny-all's `403`/`404`.
    pub(crate) fn require_resolved(&self) -> std::result::Result<(), InvokeError> {
        if matches!(self.source, PolicySource::Unresolvable) {
            return Err(InvokeError::Unavailable("the governing policy could not be resolved".to_string()));
        }
        Ok(())
    }
    /// Whether a list other than those `inherited` stands for admits `p`. Denies where the walk was not made.
    fn allows_use(&self, p: &Principal) -> bool {
        self.unwalked.is_none() && self.names_reader(p)
    }
    fn names_reader(&self, p: &Principal) -> bool {
        match self.handed_read() {
            Some((handed, read)) => handed.admits(read, &self.owner, p),
            None => self.governing_list_admits(&self.policy.read, p),
        }
    }
    pub(crate) fn allows_read(&self, p: &Principal) -> bool {
        if let Some(unwalked) = &self.unwalked {
            let (ctx, path) = &**unwalked;
            let CtxAttrs::Own(own) = &self.ctx_attrs else { return false };
            // Deny where the walk cannot tell.
            return ctx.effective_object_policy(path, own).allows_read(p);
        }
        self.names_reader(p) || self.read_above().iter().any(|l| l.reads(p))
    }

    /// The folder that hands reading down, and its list.
    fn handed_read(&self) -> Option<(&HandDown, &[Subject])> {
        let handed = self.handed.as_ref()?;
        Some((handed, handed.read.as_deref()?))
    }

    /// The lists that `inherited` adds to the deciding `read` list.
    fn read_above(&self) -> &[HandDown] {
        let read = self.handed_read().map_or(self.policy.read.as_slice(), |(_, read)| read);
        self.above_for(read)
    }

    fn above_for(&self, list: &[Subject]) -> &[HandDown] {
        if list.contains(&Subject::Inherited) {
            &self.above
        } else {
            &[]
        }
    }

    /// What the list that decides says of `p`; `None` where listing follows reading (ADR-0228 D2), as for a
    /// policy that does not resolve. Asked only of a policy whose walk was made.
    pub(crate) fn lists(&self, p: &Principal) -> Option<bool> {
        let Some(handed) = &self.handed else {
            return self.list.as_deref().map(|list| self.governing_list_admits(list, p));
        };
        let list = handed.list.as_deref()?;
        Some(handed.admits(list, &self.owner, p) || self.above_for(list).iter().any(|l| l.reads(p)))
    }

    /// Whether `list`, of the policy that governs, admits `p`.
    fn governing_list_admits(&self, list: &[Subject], p: &Principal) -> bool {
        match &self.ctx_attrs {
            CtxAttrs::Own(own) => crate::policy::list_admits(list, p, &self.owner, Some(own)),
            CtxAttrs::Anchor(anchor) => held_list_admits(list, &self.owner, anchor, p),
        }
    }
    pub(crate) fn allows_write(&self, p: &Principal) -> bool {
        self.policy.allows_write_ctx(p, &self.owner, Some(&self.ctx_attrs))
    }
    pub(crate) fn allows_delete(&self, p: &Principal) -> bool {
        self.policy.allows_delete_ctx(p, &self.owner, Some(&self.ctx_attrs))
    }
    /// Whether a write to the stored object `current` must pass the creation rule: its writer may not
    /// read it, and no `$policy` of its own admits them in `write` (an inherited grant does not count).
    fn judged_as_creation(&self, current: &crate::store::Attrs, p: &Principal) -> bool {
        !current.is_empty() && !self.allows_read(p) && !(current.contains_key("$policy") && self.allows_write(p))
    }
}

/// The object's own write decision on the EFFECTIVE policy, computed and spanned
/// ONCE per call (ADR-0100 D4: one `restact.policy` span per call) and cached in
/// `cache`. `allows_write` does not depend on the member name.
fn cached_object_write_allowed(
    cache: &mut Option<bool>,
    effective: &EffectivePolicy<'_>,
    principal: &Principal,
) -> bool {
    *cache.get_or_insert_with(|| {
        let policy_span = crate::telemetry::facade::policy_span();
        let _policy_entered = policy_span.enter();
        let allowed = effective.allows_write(principal);
        if allowed {
            crate::telemetry::facade::record_policy_allow(&policy_span);
        } else {
            crate::telemetry::facade::record_policy_deny(
                &policy_span,
                crate::telemetry::facade::PolicyDenyReason::Policy,
            );
        }
        allowed
    })
}

/// The ONE object-grant decision for a data member write (restact#284),
/// shared by the declared and undeclared arms of both write cores so they cannot
/// drift. A write decided as a creation ([`decided_as_creation`]) is admitted HERE
/// (first-writer-owns; the creation gate decides it, restact#375); any other admits
/// only what the EFFECTIVE `$policy.write` admits. `effective` is `None` only for a
/// creation (the caller skips resolving the policy then).
fn data_member_object_grant(
    current: &crate::store::Attrs,
    effective: Option<&EffectivePolicy<'_>>,
    principal: &Principal,
    cache: &mut Option<bool>,
) -> bool {
    object_grant_by(current, effective, |eff| cached_object_write_allowed(cache, eff, principal))
}

/// [`data_member_object_grant`]'s rule with the object-level decision left to the caller.
fn object_grant_by(
    current: &crate::store::Attrs,
    effective: Option<&EffectivePolicy<'_>>,
    decide: impl FnOnce(&EffectivePolicy<'_>) -> bool,
) -> bool {
    match (decided_as_creation(current), effective) {
        (false, Some(eff)) => decide(eff),
        _ => true,
    }
}

/// The object grant a data member write meets, evaluated without a `restact.policy` span or a recorded
/// outcome: for a caller asking what would be admitted, not making the write.
pub(crate) fn object_write_grant_unrecorded(
    current: &crate::store::Attrs,
    effective: &EffectivePolicy<'_>,
    principal: &Principal,
) -> bool {
    object_grant_by(current, Some(effective), |eff| eff.allows_write(principal))
}

/// Whether a call may be bound to `path`: an addressable one, or the empty path of a verb at the root. A path that a
/// caller names is checked with [`is_addressable_object_path`] before it gets here.
fn may_be_bound(path: &str) -> bool {
    path.is_empty() || is_addressable_object_path(path)
}

/// The record the read gate judges for an object the invocation is creating: `creator` stands as its `$owner`,
/// as the commit stamps it (ADR-0112 D5). With nothing written there is no creation to judge.
pub(super) fn as_created<'a>(attrs: &'a crate::store::Attrs, creator: Option<&str>) -> Cow<'a, crate::store::Attrs> {
    match creator {
        Some(creator) if !attrs.is_empty() && !attrs.contains_key("$owner") => {
            let mut stamped = attrs.clone();
            stamped.insert("$owner".to_string(), creator.into());
            Cow::Owned(stamped)
        }
        _ => Cow::Borrowed(attrs),
    }
}

/// F1: the identity an `owner` matcher in a property ACL resolves
/// against — the OBJECT's `$owner`, never the declaring verb's owner. An existing
/// ownerless object is owned by `anonymous` (ADR-0111); on a CREATING write — empty
/// attrs, or a buffered object the invocation is still creating (`$owner` is stamped
/// only at commit, C1) — `creator`, the invocation's effective writer who becomes the
/// owner, is supplied by the caller. Callers pass `Some` ONLY for a creating write.
pub(super) fn acl_owner_of(attrs: &crate::store::Attrs, creator: Option<&str>) -> String {
    stored_owner(attrs).unwrap_or_else(|| creator.unwrap_or("anonymous").to_string())
}

/// Whether a write to the record `attrs` is decided as a creation: nothing is stored, or the stored object has
/// neither `$owner` nor a `$policy` of its own. With a `$policy`, whatever it holds, the object exists and that
/// policy decides (ADR-0111).
pub(super) fn decided_as_creation(attrs: &crate::store::Attrs) -> bool {
    !attrs.contains_key("$owner") && !attrs.contains_key("$policy")
}

/// The object's `$owner` as stored; a non-string one matches no caller (ADR-0136 D6).
pub(super) fn stored_owner(attrs: &crate::store::Attrs) -> Option<String> {
    match attrs.get("$owner") {
        Some(serde_json::Value::String(o)) => Some(o.clone()),
        Some(_) => Some(crate::store::UNMATCHABLE_OWNER.to_string()),
        None => None,
    }
}

/// The per-request candidate-scan cap.
const MAX_QUERY_SCAN: usize = 10_000;

/// Most ancestor store reads one listing page may spend before it ends short with a cursor, like the
/// scan cap. The memo shares reads between rows with common ancestors; this bounds rows that share none.
const MAX_QUERY_ANCESTOR_READS: usize = 20_000;

/// Most parsed bytes of ancestor records the memo holds.
const ANCESTOR_MEMO_BYTES: usize = 8 << 20;
/// Most parsed bytes one load of a page reads, in path order and in property order.
const PATH_BATCH_BYTES: usize = 4 << 20;
const ORDERED_BATCH_BYTES: usize = 16 << 20;
/// Most bytes of readable content in one page.
const PAGE_BYTES: usize = 64 << 20;
/// Most parsed bytes the window of a placed query holds.
const PLACED_WINDOW_BYTES: usize = 64 << 20;
/// Most parsed bytes one chunk of a shape's children loads.
const SHAPE_CHUNK_BYTES: usize = 4 << 20;

/// The byte limits of one read, as a parameter so a test can make them small.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ReadLimits {
    pub(crate) path_batch: usize,
    pub(crate) ordered_batch: usize,
    pub(crate) page: usize,
    pub(crate) window: usize,
    pub(crate) shape_chunk: usize,
    pub(crate) memo: usize,
}

impl Default for ReadLimits {
    fn default() -> Self {
        ReadLimits {
            path_batch: PATH_BATCH_BYTES,
            ordered_batch: ORDERED_BATCH_BYTES,
            page: PAGE_BYTES,
            window: PLACED_WINDOW_BYTES,
            shape_chunk: SHAPE_CHUNK_BYTES,
            memo: ANCESTOR_MEMO_BYTES,
        }
    }
}

/// The most a page of a verb's `query` weighs, for a verb whose data has `memory` bytes to live in (ADR-0071 B6). The
/// rest is for the copy into the guest and for values that take more room there than the estimate says.
pub(crate) fn verb_page_bytes(memory: usize, divisor: usize) -> usize {
    (memory / divisor).min(PAGE_BYTES)
}

/// Drops the members kept only to filter and place the row, and returns what it weighs in its page: what the caller
/// is given, and nothing a hidden record can move. A number's text is left out, since the stores may spell it
/// differently. An array or object order value crosses to a verb a second time, so it counts as it does among the
/// values, also when `project` does not return it.
fn weigh_row(row: &mut crate::store::QueryObject, order_by: Option<&str>, project: Projection<'_>) -> usize {
    let order = match row.order_rank {
        1 => row.order_value.len(),
        4 | 5 => order_by.and_then(|col| row.readable.get(col)).map_or(0, crate::strict_json::parsed_size),
        _ => 0,
    };
    project.after_filter(&mut row.readable);
    crate::store::row_parsed_size(&row.readable).saturating_add(row.path.len()).saturating_add(order)
}

/// One row of a page, how many members the caller reads on its object (`None` where they may only list it) and
/// what it weighs.
struct PageRow {
    object: crate::store::QueryObject,
    members: Option<usize>,
    weight: usize,
}

impl PageRow {
    fn place(&self) -> (u8, &str, &str) {
        (self.object.order_rank, &self.object.order_value, &self.object.path)
    }

    fn cursor(&self) -> crate::store::Cursor {
        let o = &self.object;
        crate::store::Cursor::with_rank(o.order_value.clone(), o.path.clone(), o.order_rank)
    }
}

/// An owned place in a page's order: the rank of the order value, the value and the path.
type RowPlace = (u8, String, String);

/// Why a page ended short of the data is logged, so a low-yield query that keeps hitting a bound is observable
/// rather than a silent latency floor. Worker stdout is sacred, so a `tracing` event.
fn log_short_page(plane: &'static str, reason: &'static str, scanned: usize, returned: usize) {
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_GUEST_WASM,
        "{} scan_cap_hit plane={plane} reason={reason} scanned={scanned} returned={returned}",
        crate::telemetry::facade::LOG_QUERY,
    );
}

/// A member with a value that a read left out because the reader may not read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Withheld {
    pub(crate) name: String,
    pub(crate) place: Place,
}

/// Where a withheld value is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    /// Stored by the object that was read.
    Record,
    /// Stored by this ancestor.
    Ancestor(String),
    /// The declared default.
    Default,
}

/// The withheld members among `needed`, for the host's log only; `None` when there is none.
pub(crate) fn withheld_for_log<'a>(
    withheld: &[Withheld],
    needed: impl IntoIterator<Item = &'a &'a str>,
) -> Option<String> {
    let named: Vec<String> = needed
        .into_iter()
        .filter_map(|n| withheld.iter().find(|w| w.name == **n))
        .map(|w| match &w.place {
            Place::Record => w.name.clone(),
            Place::Ancestor(path) => format!("{}(inherited:{path})", w.name),
            Place::Default => format!("{}(default)", w.name),
        })
        .collect();
    (!named.is_empty()).then(|| named.join(","))
}

/// What the read core answers for one object.
enum Members {
    Readable {
        /// The readable members as kept.
        attrs: crate::store::Attrs,
        /// The holders that supplied inherited ones.
        holders: Vec<String>,
        /// How many members are readable.
        count: usize,
        /// The inherited values and defaults passed over because the reader may not read them.
        hidden: Vec<Withheld>,
        /// What the list that decides says of the reader; `None` where listing follows reading (ADR-0228).
        listed: Option<bool>,
    },
    /// Absent, or refused by the gate; `unresolvable` when no governing policy could be established, `listed`
    /// when a list names the caller all the same.
    Denied { unresolvable: bool, listed: bool },
}

impl Members {
    fn readable(self) -> Option<(crate::store::Attrs, Vec<String>)> {
        match self {
            Members::Readable { attrs, holders, .. } => Some((attrs, holders)),
            Members::Denied { .. } => None,
        }
    }
}

/// Why the read core answered nothing.
enum Unread {
    /// Something needs a value the load left out. It fails the whole page, where a row that cannot be read is
    /// skipped.
    LeftOut,
    Failed(InvokeError),
}

impl From<inherit_pass::PassError> for Unread {
    fn from(e: inherit_pass::PassError) -> Self {
        Self::Failed(e.into())
    }
}

impl From<Unread> for InvokeError {
    fn from(e: Unread) -> Self {
        match e {
            Unread::LeftOut => InvokeError::Unavailable("a stored value this read needs was not loaded".to_string()),
            Unread::Failed(e) => e,
        }
    }
}

/// One object's record as a read holds it: the values it has, and of the stored members it has none for, their
/// names and whether each value names the caller the load was made for. Ask it, not the values alone, whether a
/// member is stored.
struct Stored<'a> {
    attrs: Cow<'a, crate::store::Attrs>,
    left_out: &'a crate::store::LeftOut,
    /// What the load asked for. A value it did not ask for is not the read's to use, also where a store gave it.
    want: crate::store::Want<'a>,
}

impl<'a> Stored<'a> {
    fn whole(attrs: Cow<'a, crate::store::Attrs>) -> Self {
        static NOTHING: crate::store::LeftOut = crate::store::LeftOut(BTreeMap::new());
        Self { attrs, left_out: &NOTHING, want: crate::store::Want::All }
    }

    fn of(
        attrs: Cow<'a, crate::store::Attrs>,
        left_out: &'a crate::store::LeftOut,
        want: crate::store::Want<'a>,
    ) -> Self {
        Self { attrs, left_out, want }
    }

    fn is_empty(&self) -> bool {
        self.attrs.is_empty() && self.left_out.0.is_empty()
    }

    fn holds(&self, name: &str) -> bool {
        self.attrs.contains_key(name) || self.left_out.0.contains_key(name)
    }

    /// Every stored name, in key order.
    fn names(&self) -> BTreeSet<&String> {
        self.attrs.keys().chain(self.left_out.0.keys()).collect()
    }

    /// The value of `name`; `None` where it is not stored.
    fn value(&self, name: &str) -> Result<Option<&serde_json::Value>, Unread> {
        match self.attrs.get(name).filter(|_| self.want.builds(name)) {
            None if self.holds(name) => Err(Unread::LeftOut),
            value => Ok(value),
        }
    }

    /// The stored names this read has no value for.
    fn valueless(&self) -> impl Iterator<Item = &String> {
        self.left_out.0.keys().chain(self.attrs.keys().filter(|name| !self.want.builds(name)))
    }

    /// The left-out members whose values name `p`, as [`crate::policy::naming`] gives a member.
    fn left_out_naming<'s>(&'s self, p: &'s Principal) -> impl Iterator<Item = (String, serde_json::Value)> + 's {
        p.subject.iter().flat_map(move |subject| {
            let named = self.left_out.0.iter().filter(|(_, names_them)| **names_them);
            named.map(move |(name, _)| (name.clone(), serde_json::Value::from(subject.as_str())))
        })
    }

    /// What names `p` among the members `asked`: judged from a value here, else as the load answered.
    fn naming(&self, p: &Principal, asked: &BTreeSet<&str>) -> crate::store::Attrs {
        let mut named = crate::policy::naming(p, asked.iter().filter_map(|n| self.attrs.get_key_value(*n)));
        named.extend(self.left_out_naming(p).filter(|(name, _)| asked.contains(name.as_str())));
        named
    }

    /// The record the object's own gate reads. A `$policy` asks of a member's value only whether it names the
    /// caller, so where a left-out one does, the `$` members and what names `p` stand for the record.
    fn gate(&self, p: &Principal) -> Cow<'_, crate::store::Attrs> {
        if !self.left_out.0.values().any(|names_them| *names_them) {
            return Cow::Borrowed(&self.attrs);
        }
        let (system, members): (Vec<_>, Vec<_>) = self.attrs.iter().partition(|(name, _)| is_reserved_property(name));
        let mut gate = crate::policy::naming(p, members.into_iter());
        gate.extend(system.into_iter().map(|(name, value)| (name.clone(), value.clone())));
        gate.extend(self.left_out_naming(p));
        Cow::Owned(gate)
    }
}

/// A load left out a value the page needs: the store's fault, so there is no page.
fn left_out_fault(plane: &'static str) -> PageTokenError {
    tracing::error!(
        target: crate::telemetry::facade::TARGET_GUEST_WASM,
        "{} store_error plane={plane} err=a value the page needs was left out of its load",
        crate::telemetry::facade::LOG_QUERY,
    );
    PageTokenError::StoreUnavailable
}

#[cfg(test)]
thread_local! {
    /// What `read_members` was given on this thread: whole records of its own, and values it copied out of
    /// borrowed ones.
    pub(crate) static MEMBERS_COPIED: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

#[cfg(test)]
thread_local! {
    /// Parsed bytes the loads, page, window and memo of this thread hold now, and the most they held.
    static HELD_BYTES: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

/// The most parsed bytes the loads, page, window and memo held at once on this thread since the last reset.
#[cfg(test)]
fn held_bytes_peak() -> usize {
    HELD_BYTES.get().1
}

#[cfg(test)]
fn reset_held_bytes_peak() {
    let now = HELD_BYTES.get().0;
    HELD_BYTES.set((now, now));
}

/// Parsed bytes one part of a read holds, given back on drop.
#[derive(Default)]
struct HeldBytes(usize);

impl HeldBytes {
    fn of(bytes: usize) -> Self {
        let mut held = HeldBytes::default();
        held.add(bytes);
        held
    }

    fn bytes(&self) -> usize {
        self.0
    }

    fn add(&mut self, bytes: usize) {
        self.0 = self.0.saturating_add(bytes);
        #[cfg(test)]
        HELD_BYTES.with(|c| {
            let (now, peak) = c.get();
            c.set((now.saturating_add(bytes), peak.max(now.saturating_add(bytes))));
        });
    }

    fn give_back(&mut self, bytes: usize) {
        self.0 = self.0.saturating_sub(bytes);
        #[cfg(test)]
        HELD_BYTES.with(|c| {
            let (now, peak) = c.get();
            c.set((now.saturating_sub(bytes), peak));
        });
    }

    fn clear(&mut self) {
        self.give_back(self.0);
    }
}

impl Drop for HeldBytes {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Children `object.shape` loads before walking their ancestors under one memo.
const SHAPE_CHUNK: usize = 256;

/// Keys a placed query lists at a time, and the rows its counted reads span.
const PLACED_BATCH: usize = 256;

/// `Timeout` once the frame's wall deadline has passed (the predicate of `WallGuard::expired`), for the shape
/// and query loops.
fn wall_check(deadline: Option<std::time::Instant>) -> std::result::Result<(), InvokeError> {
    if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
        return Err(InvokeError::Timeout);
    }
    Ok(())
}

/// Whether the governance walk stops at a record with these attributes, its `$policy` covering what is below
/// (ADR-0062).
pub(crate) fn governs_descendants(record: &crate::store::Attrs) -> bool {
    record.contains_key("$policy")
        && matches!(Governance::of(&std::rc::Rc::new(record.clone()), true).0, Governance::Anchor(_))
}

/// How the governance walk reads one ancestor record. It is judged once, when the record is read.
#[derive(Clone)]
enum Governance {
    /// Nothing is stored at the path, or no policy of the record there governs a descendant.
    GovernsNothing,
    /// A marked anchor.
    Anchor(std::rc::Rc<crate::store::Attrs>),
    /// The walk cannot be completed here. Fixed text: no record content.
    Malformed(&'static str),
}

impl Governance {
    /// What `record` decides for the walk, and its `inherit` and `$policy` as parsed to tell.
    fn of(record: &std::rc::Rc<crate::store::Attrs>, inherits: bool) -> (Self, Option<ParsedPolicy>) {
        const POLICY: &str = "an ancestor's stored $policy is malformed";
        let Some(raw) = record.get("$policy").filter(|_| inherits) else { return (Governance::GovernsNothing, None) };
        // A present but malformed `$policy` is "cannot complete the evaluation", never "not an anchor".
        // A non-string `$policy` is malformed (ADR-0136 D6).
        let Some(stored) = raw.as_str().and_then(crate::store::parse_object_policy) else {
            return (Governance::Malformed(POLICY), None);
        };
        use crate::store::Inherit;
        let governance = match stored.inherit {
            Inherit::Off | Inherit::Read | Inherit::List | Inherit::ReadAndList => Governance::GovernsNothing,
            // ADR-0136 D6: a marked anchor's non-string `$owner` is malformed too, so every gate (data plane
            // AND bound-verb creation) answers the same 503, never "anonymous".
            Inherit::Folder if record.get("$owner").is_some_and(|v| !v.is_string()) => {
                Governance::Malformed("an ancestor's stored $owner is malformed")
            }
            Inherit::Folder => Governance::Anchor(record.clone()),
        };
        (governance, Some((stored.inherit, std::rc::Rc::new(ParsedRule::of(&stored)))))
    }
}

type ParsedPolicy = (crate::store::Inherit, std::rc::Rc<ParsedRule>);

/// One ancestor as read: what it decides for the walk, and its record.
#[derive(Clone)]
struct Ancestor {
    governance: Governance,
    /// `None` only in a memo entry of a governance-only scope.
    record: Option<std::rc::Rc<crate::store::Attrs>>,
    /// The record's `$policy` as the read parsed it; a memo entry keeps none.
    policy: Option<std::rc::Rc<ParsedRule>>,
    /// The `inherit` of that `$policy`, where the read parsed it.
    inherit: Option<crate::store::Inherit>,
    /// The record's parsed size, where a memo bounds what it holds.
    bytes: usize,
}

/// What a caller of the memo reads out of an ancestor.
#[derive(Clone, Copy)]
enum Need<'a> {
    Governance,
    /// The governance, and the values the ancestor holds of these names.
    Holder(&'a [&'a str]),
    Record,
}

/// The stamps of the record a walk has judged so far: of its real read, and of the read the ancestor-read bound
/// counts.
#[derive(Clone, Copy, Default)]
struct Floor {
    held: u64,
    counted: u64,
}

/// What is left of a record dropped to stay within the bound: enough to judge governance, and to skip an
/// ancestor that holds none of the names wanted. A marked anchor is cut to what its verdict reads.
struct Note {
    stamp: u64,
    governance: Governance,
    names: std::collections::BTreeSet<String>,
}

/// The memo's soundness rule: a memoised record may judge only records read before it, as an unmemoised
/// nearest-first walk does. Entries carry a growing stamp and a walk keeps a floor, the stamp of the record
/// judged so far, using a cached ancestor only above it. A batch row or direct read starts at floor 0, or at
/// its own memo stamp when an earlier row memoised it as an ancestor, which only costs re-reads. An entry's
/// judgement shares its stamp, so it is never used where its record could not be.
#[derive(Default)]
struct AncestorMemo {
    entries: std::collections::HashMap<String, (u64, Ancestor)>,
    notes: std::collections::HashMap<String, Note>,
    /// What [`MAX_QUERY_ANCESTOR_READS`] counts: the stamps the entries would have if nothing were ever dropped
    /// for its size, so that no record's size moves the count. Each says whether it would answer for a record.
    counted: std::collections::HashMap<String, (u64, bool)>,
    /// Entries keep no record but a marked anchor's: the reader asks only who governs.
    governance_only: bool,
    next: u64,
    next_counted: u64,
    misses: usize,
    /// Most parsed bytes of records, and of notes, held; unset keeps all and sizes none. `naming` holds at most
    /// as much again: each map is a part of one held record, and is forgotten with it.
    bound: Option<usize>,
    record_bytes: HeldBytes,
    note_bytes: HeldBytes,
    /// What names `naming_subject` in the records judged, by record. The `Weak` keeps an address from naming a
    /// second record.
    naming: std::collections::HashMap<*const crate::store::Attrs, Naming>,
    naming_subject: Option<String>,
}

/// A record, and its members that name the subject ([`crate::policy::naming`]).
type Naming = (std::rc::Weak<crate::store::Attrs>, std::rc::Rc<crate::store::Attrs>);

impl AncestorMemo {
    /// What names `p` in `record`, found once for each record and subject.
    fn naming(&mut self, record: &std::rc::Rc<crate::store::Attrs>, p: &Principal) -> std::rc::Rc<crate::store::Attrs> {
        if self.naming_subject != p.subject {
            self.naming.clear();
            self.naming_subject = p.subject.clone();
        }
        let (_, named) = self.naming.entry(std::rc::Rc::as_ptr(record)).or_insert_with(|| {
            (std::rc::Rc::downgrade(record), std::rc::Rc::new(crate::policy::naming(p, record.iter())))
        });
        named.clone()
    }

    /// `naming` ends with its record: a shared ancestor is read again for each row with a parent of its own.
    fn forget_naming(&mut self, record: &std::rc::Rc<crate::store::Attrs>) {
        self.naming.remove(&std::rc::Rc::as_ptr(record));
    }

    fn answer(&self, path: &str, floor: u64, need: Need<'_>) -> Option<(u64, Ancestor)> {
        if let Some((stamp, entry)) = self.entries.get(path) {
            let answers = entry.record.is_some() || matches!(need, Need::Governance);
            return (*stamp > floor && answers).then(|| (*stamp, entry.clone()));
        }
        let note = self.notes.get(path)?;
        let answers = match need {
            Need::Governance => true,
            Need::Holder(names) => names.iter().all(|name| !note.names.contains(*name)),
            Need::Record => false,
        };
        let found =
            Ancestor { governance: note.governance.clone(), record: None, policy: None, inherit: None, bytes: 0 };
        (note.stamp > floor && answers).then_some((note.stamp, found))
    }

    /// Counts one lookup, unless a memo that had dropped nothing would have answered it.
    fn count(&mut self, path: &str, floor: &mut Floor, need: Need<'_>, governance: &Governance) {
        let full = !self.governance_only || matches!(governance, Governance::Anchor(_));
        match self.counted.get(path) {
            Some(&(stamp, full)) if stamp > floor.counted && (full || matches!(need, Need::Governance)) => {
                floor.counted = stamp;
            }
            _ => {
                self.misses += 1;
                self.next_counted += 1;
                self.counted.insert(path.to_string(), (self.next_counted, full));
                floor.counted = self.next_counted;
            }
        }
    }

    /// Keeps `entry`. The held records become notes first if it would take them past the bound, so no more than
    /// the bound, or this one record over it, is held.
    fn keep(&mut self, path: &str, mut entry: Ancestor) -> u64 {
        entry.policy = None;
        if self.governance_only && !matches!(entry.governance, Governance::Anchor(_)) {
            entry.record = None;
        }
        if self.bound.is_some() {
            entry.bytes = entry.record.as_deref().map_or(0, crate::store::row_parsed_size);
        }
        if let Some((_, old)) = self.entries.remove(path) {
            self.record_bytes.give_back(old.bytes);
            if let Some(record) = &old.record {
                self.forget_naming(record);
            }
        }
        if let Some(bound) = self.bound.filter(|b| self.record_bytes.bytes().saturating_add(entry.bytes) > *b) {
            self.note_all(bound);
        }
        if let Some(note) = self.notes.remove(path) {
            self.note_bytes.give_back(note_size(&note));
            if let Governance::Anchor(cut) = &note.governance {
                self.forget_naming(cut);
            }
        }
        self.next += 1;
        self.record_bytes.add(entry.bytes);
        self.entries.insert(path.to_string(), (self.next, entry));
        self.next
    }

    /// Every held record becomes a note; notes past `bound` are dropped too.
    fn note_all(&mut self, bound: usize) {
        for (path, (stamp, entry)) in self.entries.drain() {
            let Some(record) = entry.record else { continue };
            let governance = match entry.governance {
                Governance::Anchor(anchor) => Governance::Anchor(std::rc::Rc::new(cut_to_verdict(&anchor))),
                other => other,
            };
            let note = Note { stamp, governance, names: record.keys().cloned().collect() };
            self.note_bytes.add(note_size(&note));
            if let Some(old) = self.notes.insert(path, note) {
                self.note_bytes.give_back(note_size(&old));
            }
        }
        self.record_bytes.clear();
        self.naming.clear();
        if self.note_bytes.bytes() > bound {
            self.drop_notes();
        }
    }

    fn drop_notes(&mut self) {
        self.notes.clear();
        self.note_bytes.clear();
    }

    fn drop_held(&mut self) {
        self.entries.clear();
        self.record_bytes.clear();
        self.naming.clear();
        self.drop_notes();
    }
}

fn note_size(note: &Note) -> usize {
    let names: usize = note.names.iter().map(|n| n.len() + std::mem::size_of::<String>()).sum();
    match &note.governance {
        Governance::Anchor(cut) => names + crate::store::row_parsed_size(cut),
        _ => names,
    }
}

/// The read verdict of an anchor's policy over its own record.
fn anchor_admits_read(
    policy: &crate::policy::ObjectPolicy,
    owner: &str,
    anchor: &std::rc::Rc<crate::store::Attrs>,
    p: &Principal,
) -> bool {
    held_list_admits(&policy.read, owner, anchor, p)
}

/// Whether a read list admits `p`, over the held record its matchers resolve on. Under an open memo a member list
/// is read once, not once for each row below that record.
fn held_list_admits(list: &[Subject], owner: &str, record: &std::rc::Rc<crate::store::Attrs>, p: &Principal) -> bool {
    let named = if list.iter().any(|s| matches!(s, Subject::Prop(_))) { memoised_naming(record, p) } else { None };
    crate::policy::list_admits(list, p, owner, Some(named.as_deref().unwrap_or(record)))
}

/// What names `p` in a held record, kept by the open memo; `None` with none open.
fn memoised_naming(
    record: &std::rc::Rc<crate::store::Attrs>,
    p: &Principal,
) -> Option<std::rc::Rc<crate::store::Attrs>> {
    ANCESTOR_MEMO.with(|m| m.borrow_mut().as_mut().map(|memo| memo.naming(record, p)))
}

/// The members of a marked anchor a verdict reads: its policy, its owner and what its policy names.
fn cut_to_verdict(anchor: &crate::store::Attrs) -> crate::store::Attrs {
    let stored = anchor.str_of("$policy").and_then(crate::store::parse_object_policy).unwrap_or_default();
    let (policy, list) = (stored.to_policy(), stored.list_subjects().unwrap_or_default());
    let lists = [&policy.read, &policy.write, &policy.delete, &list];
    let named = lists.into_iter().flatten().filter_map(|s| match s {
        crate::policy::Subject::Prop(name) => Some(name.as_str()),
        _ => None,
    });
    ["$policy", "$owner"]
        .into_iter()
        .chain(named)
        .filter_map(|name| anchor.get_key_value(name).map(|(k, v)| (k.clone(), v.clone())))
        .collect()
}

thread_local! {
    /// Ancestors of the one read-only operation running on this thread; `None` outside one.
    static ANCESTOR_MEMO: std::cell::RefCell<Option<AncestorMemo>> = const { std::cell::RefCell::new(None) };
}

/// Opens the ancestor memo for a read-only operation unless an outer one is open, and drops it on exit.
/// Never held across a write, a thread, a request or a store batch: a record memoised before a row was
/// fetched must not judge that row. The guard lives inside one synchronous read call.
pub(super) struct AncestorMemoScope(bool);

impl AncestorMemoScope {
    pub(super) fn open() -> Self {
        Self::open_over(false)
    }

    /// A scope for gate decisions alone, which holds no record but an anchor's. Under an outer scope, whose
    /// readers need every record, it changes nothing.
    fn open_governance() -> Self {
        Self::open_over(true)
    }

    fn open_over(governance_only: bool) -> Self {
        AncestorMemoScope(ANCESTOR_MEMO.with(|m| {
            let mut m = m.borrow_mut();
            if m.is_some() {
                return false;
            }
            *m = Some(AncestorMemo { governance_only, ..Default::default() });
            true
        }))
    }
}

impl Drop for AncestorMemoScope {
    fn drop(&mut self) {
        if self.0 {
            ANCESTOR_MEMO.with(|m| *m.borrow_mut() = None);
        }
    }
}

fn with_memo(f: impl FnOnce(&mut AncestorMemo)) {
    ANCESTOR_MEMO.with(|m| {
        if let Some(m) = m.borrow_mut().as_mut() {
            f(m);
        }
    });
}

/// Forget the memoised records, keeping the miss count so a page's read bound still spans batches.
fn ancestor_memo_clear() {
    with_memo(|m| {
        m.drop_held();
        m.counted.clear();
    });
}

/// Start the counted reads afresh, as at the start of a batch of rows.
fn ancestor_memo_new_window() {
    with_memo(|m| m.counted.clear());
}

/// Forget the held records and notes: none may judge a row loaded after it was read.
fn ancestor_memo_drop_held() {
    with_memo(AncestorMemo::drop_held);
}

/// Bound what the memo holds (see `AncestorMemo::keep`).
fn ancestor_memo_bound(bytes: usize) {
    with_memo(|m| m.bound = Some(bytes));
}

/// The memo's stamps for `path`, or 0 when it is not memoised (or no memo is open): such a record was read
/// before every memo entry, so any cached ancestor is fresh for it.
fn ancestor_memo_floor(path: &str) -> Floor {
    ANCESTOR_MEMO.with(|m| {
        let m = m.borrow();
        let Some(m) = m.as_ref() else { return Floor::default() };
        let held = m.entries.get(path).map(|(stamp, _)| *stamp).or_else(|| m.notes.get(path).map(|n| n.stamp));
        Floor { held: held.unwrap_or(0), counted: m.counted.get(path).map_or(0, |(stamp, _)| *stamp) }
    })
}

fn ancestor_memo_misses() -> usize {
    ANCESTOR_MEMO.with(|m| m.borrow().as_ref().map_or(0, |m| m.misses))
}

/// Log a rendered fault record on the guest-path target.
fn emit_fault_record(line: String) {
    emit_fault_record_on(crate::telemetry::facade::TARGET_GUEST_WASM, line);
}

/// [`emit_fault_record`] on an explicit target. A record that can carry a caller- or guest-chosen
/// path stays on `TARGET_GUEST_WASM` (never exported); only a key built from the deployed def path
/// may ride `TARGET_WASM`.
fn emit_fault_record_on(target: &'static str, line: String) {
    // `tracing` wants a literal target, so route the two known ones.
    if target == crate::telemetry::facade::TARGET_WASM {
        tracing::warn!(target: crate::telemetry::facade::TARGET_WASM, "{line}");
    } else {
        tracing::warn!(target: crate::telemetry::facade::TARGET_GUEST_WASM, "{line}");
    }
}

/// restact#205: an object-store I/O failure on a path the caller or guest may have chosen. The client gets a
/// fixed `503` message (a store error can name internal hosts); the error goes to the
/// log with the escaped path and no record content.
pub(crate) fn store_fault(path: &str, op: &str, e: &std::io::Error) -> InvokeError {
    store_fault_on(crate::telemetry::facade::TARGET_GUEST_WASM, path, op, e)
}

/// [`store_fault`] for a key built from a deployed def path (`@shared/{def_path}`), the class
/// `TARGET_WASM` admits. Any other key must use [`store_fault`].
pub(crate) fn store_fault_def_key(path: &str, op: &str, e: &std::io::Error) -> InvokeError {
    store_fault_on(crate::telemetry::facade::TARGET_WASM, path, op, e)
}

fn store_fault_on(target: &'static str, path: &str, op: &str, e: &std::io::Error) -> InvokeError {
    // The store's count check is the authoritative one: its typed refusal is the owner's cap, not a fault.
    if let Some(r) = crate::store::object_quota_refusal(e) {
        return InvokeError::Quota(crate::quota::QuotaHit::from_refusal(r));
    }
    emit_fault_record_on(target, format!("object store {op} failed for '{}': {e}", crate::egress::escape_field(path)));
    store_fault_answer(op, e)
}

/// The caller-facing half of [`store_fault`]: the fixed `503` message, with no log record. A commit
/// that logs its own record (restact#947) uses this.
pub(crate) fn store_fault_answer(op: &str, e: &std::io::Error) -> InvokeError {
    let what = if op == "read" { "read" } else { "written" };
    // Rule C (#722): the bytes this write named were reclaimed before it committed. Nothing was stored,
    // and a retry writes them again.
    if crate::store::is_blob_gone_fault(e) {
        return InvokeError::Unavailable(
            "the object store could not be written: the binary value was reclaimed before it committed; retry".into(),
        );
    }
    if crate::store::is_object_index_fault(e) {
        // Names the damaged file, never its host path.
        return InvokeError::Unavailable(format!(
            "the object store could not be {what}: its index (objects.log) is damaged or unreadable"
        ));
    }
    InvokeError::Unavailable(format!("the object store could not be {what}"))
}

/// Why a capped binary read produced no bytes (restact#999): the value is over the cap, or the
/// store faulted (an I/O error, or a `$blob` reference that is dangling or corrupt).
pub(crate) enum BlobReadError {
    OverCap,
    Fault(InvokeError),
}

impl From<crate::registry::Unready> for BlobReadError {
    fn from(why: crate::registry::Unready) -> Self {
        Self::Fault(why.into())
    }
}

/// One pass of a binary read: the result, or the blob the attributes name that the store does not hold.
enum BlobStep {
    Done(Option<(String, Vec<u8>)>),
    Missing(String),
}

/// How often a binary read starts over on fresh attributes after a miss before it answers 503 (ADR-0151 D4).
const BLOB_READ_ATTEMPTS: usize = 3;

/// restact#999: a `$blob` reference the store cannot honour: its bytes are missing (`cause` is
/// `None`) or fail content-address verification. The caller gets a fixed `500` message; the log
/// names the escaped path and the sha.
pub(crate) fn blob_integrity_fault(path: &str, sha: &str, cause: Option<&std::io::Error>) -> InvokeError {
    let why = match cause {
        Some(e) => e.to_string(),
        None => "the store holds no such blob".to_string(),
    };
    emit_fault_record(format!(
        "binary object '{}' references blob {} that cannot be served: {why}",
        crate::egress::escape_field(path),
        crate::egress::escape_field(sha)
    ));
    InvokeError::Internal(crate::executors::DAMAGED_VALUE.to_string())
}

/// `sets` with each name in `removals` added as an empty member, so the authority gates see a
/// removal as a write of that name (ADR-0127 D2). `drop_policy` leaves `$policy` out.
fn with_removals(sets: &crate::store::Attrs, removals: &BTreeSet<String>, drop_policy: bool) -> crate::store::Attrs {
    let mut all = sets.clone();
    for name in removals {
        if !(drop_policy && name == "$policy") {
            // The empty string is the pre-typed-values marker the gates already accept (only the name matters).
            all.entry(name.clone()).or_insert_with(|| serde_json::Value::from(String::new()));
        }
    }
    all
}

/// The two caller-resolved facts [`check_object_write`] cannot derive from its
/// arguments, named so a call site cannot transpose them.
#[derive(Clone, Copy, Default)]
pub(crate) struct WriteFlags {
    /// A `$policy` write already cleared `ExecCtx::may_set_policy` (ADR-0062 Q3 / ADR-0064).
    pub policy_write_authorized: bool,
    /// The object is being CREATED by this writer (a buffered object the invocation
    /// is still creating): the writer is its pending owner for `owner` matchers.
    pub pending_create: bool,
}

/// What a delete's checks learned under the object's lock, handed on to the steps that act (see
/// [`ExecCtx::delete_checks_locked`]).
pub(crate) struct DeleteChecked {
    attrs: crate::store::Attrs,
    read_set: Arc<crate::policy::PreDeleteRead>,
    routes: Vec<String>,
    span: Option<tracing::Span>,
    /// What must not be left below the object, so the commit also checks what the same invocation creates there.
    guard: Option<DeleteGuard>,
}

impl DeleteChecked {
    /// An existing object's row is never empty.
    fn holds_object(&self) -> bool {
        !self.attrs.is_empty()
    }

    pub(super) fn stores_policy(&self) -> bool {
        self.attrs.contains_key("$policy")
    }

    pub(crate) fn guard(&self) -> Option<DeleteGuard> {
        self.guard
    }

    /// The set the delete's `onDelete` carries (ADR-0159).
    pub(crate) fn read_set(&self) -> &Arc<crate::policy::PreDeleteRead> {
        &self.read_set
    }
}

/// How a delete treats the verbs anchored at the object (ADR-0030, ADR-0199 D6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CascadeMode {
    /// Leave every verb in place (implicit binding).
    None,
    /// Remove every verb anchored at the object, under the caller's manage authority (the data plane,
    /// coupled binding).
    Cascade,
    /// Refuse with `object-binding` while any verb is anchored there; with none, behave as `Cascade`.
    RefuseIfAnchored,
    /// As `RefuseIfAnchored`, but decided only once the caller holds every authority the cascade needs, so the
    /// refusal may name the verbs (`_cascade=refuse`, ADR-0219).
    RefuseAfterAuthority,
}

impl CascadeMode {
    /// The data plane's mode for a binding: coupled modes cascade.
    pub(crate) fn of_coupled(coupled: bool) -> Self {
        if coupled {
            CascadeMode::Cascade
        } else {
            CascadeMode::None
        }
    }

    /// This mode for one `DELETE` request, which may ask that no verb be removed.
    pub(crate) fn for_request(self, pre: Option<&crate::Preconditions>) -> Self {
        match self {
            CascadeMode::Cascade if pre.is_some_and(|p| p.refuse_cascade) => CascadeMode::RefuseAfterAuthority,
            mode => mode,
        }
    }

    /// The mode of a verb's own delete. Decision rule: no verb removes a verb, so a coupled mode refuses
    /// where the data plane would cascade, and an uncoupled one leaves verbs alone.
    pub(crate) fn for_verb_delete(binding: crate::policy::ObjectBinding) -> Self {
        if binding.is_coupled() {
            CascadeMode::RefuseIfAnchored
        } else {
            CascadeMode::None
        }
    }

    /// The lock a delete at `object_path` takes beside the object's, for the shared state it removes. A mode that
    /// leaves verbs alone removes none.
    pub(crate) fn shared_lock(self, object_path: &str) -> Option<String> {
        self.cascades().then(|| crate::registry::shared_lock_key(object_path))
    }

    /// Whether the anchored-definition set is read at all.
    pub(super) fn cascades(self) -> bool {
        self != CascadeMode::None
    }
}

/// What a delete's authority check hands the rest of the delete.
struct DeleteAuthority {
    /// The read set an `onDelete` carries (ADR-0159), from the policy value that decided this delete.
    read_set: Arc<crate::policy::PreDeleteRead>,
    /// The caller may read the object, so a later refusal is honest rather than `not-found`.
    can_read: bool,
}

/// The detail of a strict-mode refusal of a verb's delete: names no verb and no route.
const OBJECT_BINDING_VERB_DELETE_DETAIL: &str =
    "a verb is bound to this object, so a verb may not delete it (strict object binding)";

/// The most definition paths the refusal of a cascade lists.
const MAX_BLOCKING_VERBS: usize = 16;

/// The verbs a delete keeps for a closed rule.
#[derive(Default)]
struct KeptRules {
    routes: Vec<String>,
    /// One of them holds a rule whose opening write the overlap rule does not refuse.
    openable: bool,
    /// Set where the overlap rule refuses the write that opens one of their rules: whether a higher owner's rule is
    /// among the causes.
    higher_owner: Option<bool>,
    /// A higher owner's rule stays in the way even with the same read list.
    remove_only: bool,
    /// The stored matchers to correct before the rules the detail says to open can be opened, each with its place.
    unaccepted: Vec<String>,
    /// A verb with such a matcher may take no write that corrects it.
    only_opening: bool,
}

/// The verbs among `recs` a delete may not remove: the elevated ones, or every one where the request asked.
fn kept_routes(recs: &[crate::store::DeploymentRecord], mode: CascadeMode) -> Vec<String> {
    let asked = mode == CascadeMode::RefuseAfterAuthority;
    recs.iter().filter(|r| asked || r.runs_as_owner || r.invoker_grant).map(|r| r.route.clone()).collect()
}

/// An object delete never removes a verb that runs as its owner or has the invoker grant (ADR-0217), nor any
/// verb where the request asked for none (ADR-0219), nor one with a closed declaration while objects are stored
/// below (`ruled_by`): the refusal lists them, sorted and bounded, so the caller can deal with each one.
fn blocked_cascade_refusal(
    object_path: &str,
    principal: &Principal,
    mode: CascadeMode,
    holds_object: bool,
    mut verbs: Vec<String>,
    ruled_by: KeptRules,
) -> InvokeError {
    let elevated = !verbs.is_empty();
    let ruled = !ruled_by.routes.is_empty();
    verbs.extend(ruled_by.routes);
    verbs.sort();
    verbs.dedup();
    let total = verbs.len();
    verbs.truncate(MAX_BLOCKING_VERBS);
    let first = verbs.first().cloned().unwrap_or_default();
    let x = crate::egress::escape_field(object_path);
    let who = crate::egress::escape_field(principal.label());
    let asked = mode == CascadeMode::RefuseAfterAuthority;
    let which = if asked {
        "are bound and the request asked not to remove any"
    } else if !ruled {
        "run as their owner or have the invoker grant"
    } else {
        "were kept: at least one has a closed read rule"
    };
    tracing::warn!(
        target: TARGET_MGMT,
        "object-binding: refused delete of '{x}' by {who}: verbs {which} ({total}, first {first:?})"
    );
    let count = if total > MAX_BLOCKING_VERBS { format!("more than {MAX_BLOCKING_VERBS}") } else { total.to_string() };
    let outcome = if holds_object {
        format!("object '{object_path}' was not deleted")
    } else {
        format!("nothing was removed at '{object_path}', which holds no object")
    };
    if ruled {
        let one = total == 1;
        let (noun, declare) = if one { ("verb", "declares") } else { ("verbs", "declare") };
        let what = "a data property that is shared or not readable by public";
        let why = if elevated {
            let (run, have) = if one { ("runs as its owner", "has") } else { ("run as their owner", "have") };
            format!(
                "{count} {noun} would be removed with it that {run}, {have} the invoker grant, or {declare} {what} \
                 while objects are stored below it"
            )
        } else {
            format!("objects are stored below it, and {count} {noun} that would be removed with it {declare} {what}")
        };
        let open =
            "GET /act/<verb>/props and PUT that list back with its ETag as If-Match, changing only each such property \
             to scope instance and read [\"public\"] and leaving every other name and field as it is, because a PUT \
             replaces the whole list; everyone who may read an object can then read a value it holds under that name";
        // An opening write the overlap rule refuses (ADR-0220) is not offered.
        let overlap = ruled_by.higher_owner.map(|higher| {
            if higher {
                let or_same = if ruled_by.remove_only { "" } else { " or give it the same read list" };
                format!(
                    "At least one of these rules overlaps a rule of a higher owner, who has to remove that rule{or_same} \
                     first; opening theirs is not enough."
                )
            } else {
                let how = if ruled_by.openable { " the same way".to_string() } else { format!(": {open}") };
                format!(
                    "At least one of these rules overlaps another verb's rule, so opening it here is refused. Where \
                     one of the two rules is open, or both are instance rules with the same read list, first delete one \
                     verb's code (DELETE /act/<verb>/code), the open one if there is one, then open the rule that \
                     stays{how}. Then delete the object. Two overlapping closed rules that differ, or are shared, \
                     have no step besides deleting the objects stored below."
                )
            }
        });
        let delete_elevated =
            "Delete each verb there that runs as its owner or has the invoker grant (DELETE /act/<verb>/code)";
        let steps = match overlap {
            Some(overlap) => {
                let opening = if ruled_by.openable {
                    format!("Where opening a rule of a verb in restact_blocking_verbs is not refused, {open}. ")
                } else {
                    String::new()
                };
                let removing = if elevated { format!("{delete_elevated}. ") } else { String::new() };
                format!("{opening}{removing}{overlap}")
            }
            None if elevated => format!(
                "Where a verb in restact_blocking_verbs has such a property, {open}. {delete_elevated}, then delete \
                 the object."
            ),
            None => format!("On each verb in restact_blocking_verbs, {open}. Then delete the object."),
        };
        // The write that opens a closed rule is admitted without the object; a verb delete and any other write are not.
        let deletes_code = elevated || ruled_by.higher_owner == Some(false);
        let create = !holds_object && (deletes_code || !ruled_by.unaccepted.is_empty());
        let correct = match super::manage::correct_first(&ruled_by.unaccepted, ruled_by.only_opening) {
            none if none.is_empty() => none,
            step if create => format!("Then {step}"),
            step => format!("First, {step}"),
        };
        // A correction changes what the overlap rule compares, so a rule in the way of the opening may refuse it too.
        let correct = if correct.is_empty() || ruled_by.higher_owner.is_none() {
            correct
        } else {
            format!(
                "{correct}Where another verb's rule refuses that correction, that rule has to be out of the way first, \
                 as described next. "
            )
        };
        let create = if create { "Create the object again first. " } else { "" };
        return InvokeError::BlockedByVerbs {
            detail: format!(
                "{outcome}: {why}, '{first}' first. This is not retryable: resubmitting the request unchanged will \
                 not succeed. {create}{correct}{steps}"
            ),
            verbs,
        };
    }
    let why = match (asked, total) {
        (true, 1) => format!("{count} verb is bound to it and the request asked not to remove any (_cascade=refuse)"),
        (true, _) => {
            format!("{count} verbs are bound to it and the request asked not to remove any (_cascade=refuse)")
        }
        (false, 1) => format!("{count} verb that runs as its owner or has the invoker grant would be removed with it"),
        (false, _) => {
            format!("{count} verbs that run as their owner or have the invoker grant would be removed with it")
        }
    };
    // With no object, a strict binding refuses a verb's own delete until the object is there again.
    let first_step = if holds_object { "Delete" } else { "Create the object again, delete" };
    InvokeError::BlockedByVerbs {
        detail: format!(
            "{outcome}: {why}, '{first}' first. This is not retryable: resubmitting the request unchanged will not \
             succeed. {first_step} each verb in restact_blocking_verbs (DELETE /act/<verb>/code), then delete \
             the object."
        ),
        verbs,
    }
}

/// The refusals a delete makes from the path alone, before any lock or read.
pub(crate) fn refuse_unaddressable_delete(object_path: &str) -> std::result::Result<(), InvokeError> {
    refuse_over_cap(object_path)?;
    // Reserved internal keys are not client-addressable objects: a `DELETE /act/@shared/<def>` would forge
    // component-private state.
    if !is_addressable_object_path(object_path) {
        return Err(InvokeError::Forbidden("object path is empty or uses the reserved '@' namespace".into()));
    }
    Ok(())
}

/// A caller's step in a delete: `pre_check` or `pre_step` of [`ExecCtx::object_delete_locked_tracked`].
type DeletePreStep<'a> = dyn FnMut(&crate::store::Attrs) -> std::result::Result<(), InvokeError> + 'a;

/// The refusal an anonymous `set-subject` meets once every check has passed (ADR-0173 D7).
pub(crate) const NO_SUBJECT_REFUSAL: &str = "the anonymous caller has no subject to write";

impl ExecCtx {
    /// Nothing is written below a secrets mount path (restactd#2531), decided from the path and pattern alone.
    pub(super) fn below_mount_refusal(&self, path: &str) -> std::result::Result<(), InvokeError> {
        if self.secrets_mount_pattern.as_deref().is_some_and(|m| crate::secrets::below_mount(m, path)) {
            return Err(InvokeError::BadRequest(crate::secrets::BELOW_MOUNT_REFUSAL.into()));
        }
        Ok(())
    }

    /// Every write's refusals that read nothing stored: below the mount, then [`write_stateless_refusal`].
    pub(super) fn write_path_refusal(
        &self,
        path: &str,
        incoming: &crate::store::Attrs,
    ) -> std::result::Result<(), InvokeError> {
        self.below_mount_refusal(path)?;
        write_stateless_refusal(&self.registry, path, incoming)
    }
}

/// The write refusals that never depend on what is stored at the path: a reserved path, a
/// reserved-namespace name, a shared-scoped member. They are answered `403` whether or not the
/// object exists, so callers run this BEFORE any step that could answer not-found for a
/// caller who may not read the object.
pub(crate) fn write_stateless_refusal(
    registry: &Registry,
    object_path: &str,
    incoming: &crate::store::Attrs,
) -> std::result::Result<(), InvokeError> {
    // restact#257 / ADR-0109 D12: the delegation paths are reserved on every server.
    // The data plane already answers them 404; this is the wasm host-import write
    // paths' (set-at, set-at-if, the atomic foreign buffer and commit) refusal,
    // surfaced like a policy denial and naming nothing about the path's contents.
    if crate::grants::is_reserved_object_path(object_path) {
        return Err(InvokeError::Forbidden(format!("may not write '{object_path}' (reserved path)")));
    }
    for name in incoming.keys() {
        match registry.resolve_property(object_path, name) {
            // `shared` state is single-valued on the definition object and not part of a
            // concrete object's representation; it is written through a verb's
            // `object::set` (review H-sec1).
            Some(rule) if rule.is_shared() => {
                return Err(InvokeError::Forbidden(format!(
                    "property '{name}' is shared-scoped; write it through a verb"
                )));
            }
            Some(_) => {}
            // `$policy` and `$owner` are the only reserved fields a client may write
            // (ADR-0031/ADR-0034); every other `$`- or `@`-name is reserved.
            None => {
                if is_reserved_property(name) && name != "$policy" && name != "$owner" {
                    return Err(InvokeError::Forbidden(format!("'{name}' is in a reserved namespace")));
                }
            }
        }
    }
    Ok(())
}

/// The invocation write scope's refusal (ADR-0187): a write by a frame the scope binds, whose `target` the scope does
/// not hold, is `forbidden` with one fixed sentence. Pure and decided from the target's path alone, so every write site
/// calls it BEFORE it reads anything stored there and an existing, an absent and an unreadable object answer alike.
pub(crate) fn write_scope_refusal(
    scope: Option<&crate::write_scope::TreeWriteScope>,
    frame: &Principal,
    target: &str,
) -> std::result::Result<(), InvokeError> {
    match scope {
        Some(s) if s.binds(frame) && !s.contains(target) => {
            Err(InvokeError::Forbidden(crate::write_scope::REFUSAL.to_string()))
        }
        _ => Ok(()),
    }
}

/// The write-authorization core of `write_object_props` (ADR-0034/ADR-0031,
/// factored out for ADR-0046): every per-name gate, evaluated against an
/// arbitrary CURRENT view of the object's attrs — a fresh reload under the
/// per-key lock (the data plane / `set-at` commit), or a buffered snapshot (the
/// atomic-invocation foreign-write check). Pure: no I/O, no locks, no mutation;
/// the caller owns merge, `$owner` stamping, size caps, and persistence.
///
/// Gates, in order: the `$owner` ownership-is-fixed rule (ADR-0111 D1);
/// then per name — a DECLARED property's shared-scope refusal + every write list of its rule
/// (registry-wide, the `owner` matcher against the OBJECT's `$owner`, with `current` as the `prop:`
/// matcher context) + `final`; an UNDECLARED one's reserved-name refusal
/// (`$policy` excepted) + the object-level `$policy.write` (not on a write decided as
/// a creation — first-writer-owns).
///
/// `effective` is the resolved object-level policy (ADR-0062): the object's own
/// `$policy`, else a governing anchor's, else the default — so an undeclared
/// write to a governed descendant is gated by the anchor (full governance). When
/// the inheritance feature is off it is exactly `object_policy_from_attrs(current)`
/// against the object's own `$owner`, so this path is byte-identical to before.
/// `flags.policy_write_authorized` is set by the caller (which has store access to
/// resolve the anchor) once `ExecCtx::may_set_policy` has admitted a `$policy` write;
/// a `$policy` member without it is refused here.
pub(crate) fn check_object_write(
    registry: &Registry,
    object_path: &str,
    principal: &Principal,
    current: &crate::store::Attrs,
    incoming: &crate::store::Attrs,
    effective: &EffectivePolicy<'_>,
    flags: WriteFlags,
) -> std::result::Result<(), InvokeError> {
    let WriteFlags { policy_write_authorized, pending_create } = flags;
    let caller = principal.label();
    write_stateless_refusal(registry, object_path, incoming)?;
    let object_owner = current.str_of("$owner").map(String::from);
    // `effective.allows_write(principal)` does
    // NOT depend on `name` — cached after the FIRST property that needs it,
    // so a PUT with N undeclared properties mints exactly ONE
    // `restact.policy` span for the whole call, not one per property.
    let mut object_write_allowed: Option<bool> = None;
    // What names the caller for a `prop:` matcher, each list read once for all properties written.
    let named = std::cell::OnceCell::new();
    // Ownership is fixed (ADR-0111 D1): `$owner` is still accepted on the wire,
    // but only as a no-op restatement. It is admitted when (1) the caller is the
    // object's current effective owner (an unowned object's owner is
    // `anonymous`) and (2) the value (already trimmed upstream, `data_plane_op`)
    // equals that owner. Everything else is one refusal, so a non-owner learns
    // nothing about who the owner is. Verbs can't reach this: `set`/`set-at`
    // reject all reserved names.
    if let Some(incoming_owner) = incoming.get("$owner") {
        let current_owner = object_owner.as_deref().unwrap_or("anonymous");
        if current_owner != caller || incoming_owner != current_owner {
            return Err(InvokeError::Forbidden(format!(
                "may not change the owner of '{object_path}' (ownership is fixed)"
            )));
        }
    }
    // A write with no properties is still a write to the stored object: it refreshes the object's
    // provenance and fires its hooks, so it needs the same object-level write grant a property
    // write meets.
    if incoming.is_empty()
        && !current.is_empty()
        && !data_member_object_grant(current, Some(effective), principal, &mut object_write_allowed)
    {
        return Err(InvokeError::Forbidden(format!("may not write '{object_path}'")));
    }
    for name in incoming.keys() {
        match registry.resolve_property(object_path, name) {
            Some(rule) => {
                // `shared` state is single-valued on the definition object and
                // not part of a concrete object's representation; it must be
                // written through a verb's `object::set` (review H-sec1).
                // (a shared-scoped member is refused up front by `write_stateless_refusal`)
                // restact#284: the object's own write grant first — a
                // declared ACL only NARROWS it — then the ACL, then `final`, so a
                // caller without the grant never learns whether a member is set.
                // The same helper (and denial message) as the undeclared arm.
                if !data_member_object_grant(current, Some(effective), principal, &mut object_write_allowed) {
                    return Err(InvokeError::Forbidden(format!("may not write '{object_path}'")));
                }
                // F1: `owner` is the object's `$owner` (the writer, on a creating write).
                let acl_owner = acl_owner_of(current, (pending_create || current.is_empty()).then_some(caller));
                let named = named.get_or_init(|| crate::policy::naming(principal, current.iter()));
                if !rule.admits_write(principal, &acl_owner, named) {
                    return Err(InvokeError::PropertyForbidden(format!("may not write property '{name}'")));
                }
                if rule.is_final() && current.contains_key(name) {
                    return Err(InvokeError::PropertyFinal(format!(
                        "property '{name}' is final (write-once) and already set"
                    )));
                }
            }
            None => {
                if name == "$owner" {
                    // `$owner` restatement — gated above (current owner, same
                    // value), NOT by `$policy.write`.
                } else {
                    // `$policy` and `$owner` are the only reserved fields a
                    // client may write (ADR-0031/ADR-0034); every other `$`-name
                    // is a host-managed system field. `$policy` is the owner's alone, decided
                    // by `may_set_policy` before this point.
                    if name == "$policy" && policy_write_authorized {
                        // authorized by the caller's manage check — allow.
                    } else if name == "$policy" {
                        // Every `$policy` write is decided by `may_set_policy` before this point.
                        return Err(InvokeError::Forbidden(format!(
                            "writing '$policy' on '{object_path}' requires its owner"
                        )));
                    } else if !decided_as_creation(current) {
                        // Object-level write gate on the EFFECTIVE policy (own,
                        // inherited, or default; the owner it resolves against is
                        // embedded in `effective`, `anonymous` where none is stored,
                        // ADR-0111). A write decided as a creation is first-writer-owns,
                        // admission-gated separately (`check_creation_gate`).
                        // ADR-0100 D4: `restact.policy`
                        // — the data-plane arm's object-level `$policy.write`
                        // decision, mirroring `object_read_allowed_checked`'s span
                        // (previously only a denied READ minted one, never a
                        // denied WRITE). Computed
                        // and spanned ONCE per call (cached above), not once
                        // per property that reaches this branch.
                        let write_allowed =
                            cached_object_write_allowed(&mut object_write_allowed, effective, principal);
                        if !write_allowed {
                            return Err(InvokeError::Forbidden(format!("may not write '{object_path}'")));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Is `principal` the `$owner` recorded in `attrs`? A missing owner is `anonymous`; a
/// non-string one matches no caller (ADR-0136 D6).
fn owns(principal: &Principal, attrs: &crate::store::Attrs) -> bool {
    crate::policy::Subject::Owner.matches_ctx(principal, &acl_owner_of(attrs, None), Some(attrs))
}

/// The three members of an object's binary reference. A verb's `set-bytes` is the only verb path
/// that writes them, and the host derives them from the bytes (#227).
pub(crate) const BLOB_REF_KEYS: [&str; 3] = ["$blob", "$blob-type", "$blob-size"];

/// Is `name` one of the binary reference's members?
pub(crate) fn is_blob_ref_key(name: &str) -> bool {
    BLOB_REF_KEYS.contains(&name)
}

/// What a frame's own writes left in its overlay of an object: the part of the overlay a creation would hold.
pub(crate) fn own_writes(overlay: &crate::store::Attrs, wrote: &HashSet<String>) -> crate::store::Attrs {
    overlay.iter().filter(|(k, _)| wrote.contains(*k)).map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// Set the binary reference of `attrs` to `sha` / `ct` / `len`, leaving every other member alone.
pub(crate) fn insert_blob_ref(attrs: &mut crate::store::Attrs, sha: &str, ct: &str, len: usize) {
    attrs.insert("$blob".to_string(), serde_json::Value::from(sha.to_string()));
    attrs.insert("$blob-type".to_string(), serde_json::Value::from(ct.to_string()));
    attrs.insert("$blob-size".to_string(), serde_json::Value::from(len.to_string()));
}

/// Remove the binary reference of `attrs`, leaving every other member alone.
pub(crate) fn drop_blob_ref(attrs: &mut crate::store::Attrs) {
    for k in BLOB_REF_KEYS {
        attrs.remove(k);
    }
}

/// `remove-bytes` of an object that holds no binary value succeeds and writes nothing: no provenance stamp, no ETag
/// change, no event (the draft: "succeeds and changes nothing").
pub(crate) fn remove_bytes_is_noop(view: &crate::store::Attrs) -> bool {
    !view.contains_key("$blob")
}

/// Whether a removal that took a binary value away is announced as a change (`onChange`, and its hook). The drafts
/// are silent on events for the bytes functions; a binary write is announced, so its removal is.
pub(crate) fn remove_bytes_announces(removed: bool) -> bool {
    removed
}

/// Whether a committed write whose only effect is taking the whole binary reference away is announced: the one switch
/// every commit path consults (the default-level foreign removal, the bound commit and the atomic commit). A write
/// that changes anything else is always announced.
pub(crate) fn change_announces(only_blob_removal: bool) -> bool {
    !only_blob_removal || remove_bytes_announces(true)
}

/// Whether `principal` is the subject the stored row names as its owner. A caller with no subject, or the
/// reserved `anonymous`, never is.
fn is_recorded_owner(current: &crate::store::Attrs, principal: &Principal) -> bool {
    principal.subject.as_deref().is_some_and(|s| s != "anonymous" && current.str_of("$owner") == Some(s))
}

/// What `remove-bytes` answers where no object is in view: `not-found`, as a removal of a property does.
pub(crate) fn remove_bytes_absent_object() -> InvokeError {
    InvokeError::NotFound
}

/// The object-size caps (keys and bytes) over the attribute map about to be stored: the
/// candidate post-merge map, shared by `write_object_props` and the atomic-invocation
/// buffered/commit paths.
/// The host-owned provenance record (ADR-0109 D10) is excluded from BOTH counts: it is
/// stamped after this check at every write site, so counting it here would let one write
/// store an object whose NEXT write is refused (the stored map would already exceed the
/// cap the check sees). It is a facet only, never part of a representation, so the cap
/// users see stays the documented one; the record itself is bounded (two members of two
/// ids and a timestamp).
pub(crate) fn check_object_size(merged: &crate::store::Attrs) -> std::result::Result<(), InvokeError> {
    check_object_size_with(merged, None)
}

/// [`check_object_size`] over `base` as if `extra` (name, value) were merged into
/// it — without cloning the map, for the per-call bound `set` check.
pub(crate) fn check_object_size_with(
    base: &crate::store::Attrs,
    extra: Option<(&str, &serde_json::Value)>,
) -> std::result::Result<(), InvokeError> {
    check_object_size_stamped(base, extra, None)
}

/// [`check_object_size_with`] that also counts the `$owner` a create stamps at
/// commit (`owner_stamp` = the label), when `base` does not hold one yet.
pub(crate) fn check_object_size_stamped(
    base: &crate::store::Attrs,
    extra: Option<(&str, &serde_json::Value)>,
    owner_stamp: Option<&str>,
) -> std::result::Result<(), InvokeError> {
    let host_owned = |k: &str| k == crate::provenance::ATTR || k == crate::replay_floor::ATTR;
    let replaced = |k: &str| extra.is_some_and(|(n, _)| n == k);
    let mut keys = base.keys().filter(|k| !host_owned(k) && !replaced(k)).count();
    let mut bytes: usize = base
        .iter()
        .filter(|(k, _)| !host_owned(k) && !replaced(k))
        .map(|(k, v)| k.len() + crate::store::value_size(v))
        .sum();
    if let Some((n, v)) = extra {
        if !host_owned(n) {
            keys += 1;
            bytes += n.len() + crate::store::value_size(v);
        }
    }
    if let Some(label) = owner_stamp {
        if !base.contains_key("$owner") {
            keys += 1;
            bytes += "$owner".len() + label.len();
        }
    }
    if keys > MAX_OBJECT_KEYS {
        return Err(InvokeError::TooLarge(format!("object would have {keys} properties; limit is {MAX_OBJECT_KEYS}")));
    }
    if bytes > MAX_OBJECT_BYTES {
        return Err(InvokeError::TooLarge(format!("object data is {bytes} bytes; limit is {MAX_OBJECT_BYTES}")));
    }
    // The bytes cap bounds neither the value count nor what the object takes once parsed (ADR-0136).
    let stamp = owner_stamp.filter(|_| !base.contains_key("$owner")).map(serde_json::Value::from);
    let held = base
        .iter()
        .filter(|(k, _)| !host_owned(k) && !replaced(k))
        .map(|(k, v)| (k.as_str(), v))
        .chain(extra)
        .chain(stamp.as_ref().map(|v| ("$owner", v)));
    let parsed = crate::strict_json::check_held(held).map_err(InvokeError::TooLarge)?;
    let cap = crate::strict_json::MAX_OBJECT_PARSED_BYTES;
    if parsed > cap {
        return Err(InvokeError::TooLarge(format!(
            "object would take more than {cap} bytes (24 MiB) once parsed, the limit for one object"
        )));
    }
    Ok(())
}

// The whole-object read gate now lives on `ExecCtx` as
// `object_read_allowed_checked(object_path, attrs, principal)` (ADR-0062), so it can
// resolve a governing ancestor anchor in addition to the object's own `$policy`.
// See the method above; the former free fn (own-attrs only) was folded into it.

/// The strict ancestor object paths of `object_path`, nearest first, excluding the
/// object itself and the (non-writable) service root. `docs/123` → `["docs"]`;
/// `a/b/c` → `["a/b", "a"]`; a single-segment path → `[]`. Backs value inheritance
/// (ADR-0031), which reads the nearest ancestor that holds the property.
pub(crate) fn ancestor_paths(object_path: &str) -> Vec<String> {
    let mut segs: Vec<&str> = object_path.split('/').filter(|s| !s.is_empty()).collect();
    segs.pop(); // drop the object itself
    let mut out = Vec::new();
    while !segs.is_empty() {
        out.push(segs.join("/"));
        segs.pop();
    }
    out
}

#[cfg(test)]
mod hook_gate_carried_tests;

#[cfg(test)]
mod inherit_get_reads_tests;

#[cfg(test)]
mod inherit_one_pass_tests;

#[cfg(test)]
pub(crate) mod inherit_test_hooks;

#[cfg(test)]
mod long_key_tests;

#[cfg(test)]
mod page_end_tests;

#[cfg(test)]
mod page_limit_tests;

#[cfg(test)]
mod query_select_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page_token::{QueryIdentity, TokenPlane};
    use crate::policy::{PropAcl, Subject};
    use crate::store::MemStore;
    use crate::tests::test_support::seal_core;
    use crate::tests::BlobUnbounded;

    /// An `inherit`-declared property with a default, like an `aura` declared on a
    /// prototype verb such as `things:show` — the shape that surfaced the
    /// phantom-existence bug.
    fn inherit_pdef(name: &str, default: &str) -> PropertyDef {
        PropertyDef {
            name: name.to_string(),
            scope: PropScope::Instance,
            final_: false,
            ty: None,
            default: Some(serde_json::Value::from(default)),
            inherit: true,
            acl: PropAcl::default_acl(),
        }
    }

    fn verb_with_prop(prop: PropertyDef) -> DeployedVerb {
        DeployedVerb {
            call_owners: Default::default(),
            declared: Default::default(),
            owner_authored: false,
            code_writer: crate::registry::CodeWriter::NotOwner,
            anonymous_code: false,
            http: None,
            sha256: "deadbeef".into(),
            kind: VerbKind::Function,
            limits: Limits::default(),
            imports: vec![],
            allowed_calls: HashSet::new(),
            action_calls: Default::default(),
            policy: Policy::default_for("anonymous"),
            granted_compose: false,
            granted_data: false,
            granted_event: false,
            granted_llm: false,
            source_media_type: "application/wasm".into(),
            source_sha256: None,
            produces: None,
            description: None,
            requires: Vec::new(),
            schemas: Default::default(),
            data_properties: vec![prop.into()],
            runs_as_owner: false,
            invoker_grant: false,
            invoker_via: Vec::new(),
            elevated: None,
            paused: false,
            code_fault: None,
            native: None,
        }
    }

    #[test]
    fn ancestor_paths_walks_strict_cases() {
        fn ancestor_paths_walks_strict_ancestors_nearest_first() {
            assert_eq!(ancestor_paths("docs/123"), vec!["docs".to_string()]);
            assert_eq!(ancestor_paths("a/b/c"), vec!["a/b".to_string(), "a".to_string()]);
            // A single-segment object inherits only from the (non-writable) root → none.
            assert!(ancestor_paths("docs").is_empty());
            assert!(ancestor_paths("").is_empty());
            // Leading/trailing/internal empty segments are ignored.
            assert_eq!(ancestor_paths("/x/y/"), vec!["x".to_string()]);
        }
        /// Regression (ADR-0031 existence semantics): a never-created path under a
        /// prototype that declares an `inherit` default must be ABSENT (`read_object`
        /// → `None`, the data plane 404 and the SSE gate's `object_get` denial), while
        /// an object that DOES have stored data still inherits the unset default. This
        /// is the bug where `GET /act/things/anything` returned 200 `{"aura": …}` for a
        /// path that was never created.
        fn inherited_default_never_resurrects_a_phantom_path() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            // Declare `aura` (inherit + default) on the `things` collection — no wasm
            // needed; inject straight into the registry the same way the registry tests
            // build verbs. Instances of `things` would inherit `aura` if they existed.
            exec.ctx.registry.insert(
                "things",
                "examine",
                verb_with_prop(inherit_pdef("aura", "an unremarkable presence.")),
            );
            let anon = Principal::anonymous();

            // A never-created child is absent despite the inheritable default.
            assert!(
                exec.object_get("things/phantom", &anon).is_none(),
                "a never-created path must be 404, not resurrected by an inherited default"
            );
            // `object.get-at` into the same foreign phantom must agree (no inheritance
            // oracle that the data plane would 404 on).
            assert!(
                exec.ctx.object_get_at("things/phantom", "aura", &anon).is_none(),
                "get-at must not read an inherited default off a foreign phantom path"
            );

            // An object with its OWN stored data exists, and inheritance enriches its
            // unset declared property with the default.
            let mut attrs = BTreeMap::new();
            attrs.insert("note".to_string(), serde_json::Value::from("n".to_string()));
            exec.object_put("things/real", &anon, attrs, None).expect("put");
            let repr = exec.object_get("things/real", &anon).expect("existing object is readable");
            assert_eq!(
                repr.str_of("aura"),
                Some("an unremarkable presence."),
                "an existing object still inherits the declared default"
            );
            assert_eq!(repr.str_of("note"), Some("n"), "own stored data is present");
        }
        /// An object that exists but stores a LOCAL value for the inheriting property
        /// keeps its own value (inheritance is enrichment of UNSET properties only),
        /// and an object with no readable properties still exists (empty `{}`, not 404).
        fn local_value_wins_and_empty_object_still_exists() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            exec.ctx.registry.insert("things", "examine", verb_with_prop(inherit_pdef("aura", "default")));
            let anon = Principal::anonymous();

            let mut attrs = BTreeMap::new();
            attrs.insert("aura".to_string(), serde_json::Value::from("a haunting chill.".to_string()));
            exec.object_put("things/haunted", &anon, attrs, None).expect("put");
            let repr = exec.object_get("things/haunted", &anon).expect("exists");
            assert_eq!(repr.str_of("aura"), Some("a haunting chill."), "local value overrides the default");
        }
        crate::tests::test_support::run_cases!(
            ancestor_paths_walks_strict_ancestors_nearest_first,
            inherited_default_never_resurrects_a_phantom_path,
            local_value_wins_and_empty_object_still_exists,
        );
    }

    // ---- C1: the `object` capability mirrors the data-plane enforcement core ----

    fn alice() -> Principal {
        Principal { subject: Some("alice".into()), ..Default::default() }
    }
    fn bob() -> Principal {
        Principal { subject: Some("bob".into()), ..Default::default() }
    }

    /// A verb owned by `owner` declaring one property (a test helper; the `owner`
    /// matcher resolves against the object's `$owner`, which each test sets).
    fn verb_owned_by(owner: &str, prop: PropertyDef) -> DeployedVerb {
        let mut dv = verb_with_prop(prop);
        dv.policy = Policy::default_for(owner);
        dv.granted_data = true;
        dv
    }

    fn acl_pdef(name: &str, scope: PropScope, read: Subject, write: Subject) -> PropertyDef {
        PropertyDef {
            name: name.to_string(),
            scope,
            final_: false,
            ty: None,
            default: None,
            inherit: false,
            acl: PropAcl { read: vec![read], write: vec![write] },
        }
    }

    /// Store an object with an explicit `$owner` and a restrictive `$policy`.
    fn put_protected(exec: &WasmtimeExecutor, path: &str, owner: &str, policy_json: &str, body: &[(&str, &str)]) {
        let mut attrs = BTreeMap::new();
        attrs.insert("$owner".to_string(), serde_json::Value::from(owner.to_string()));
        attrs.insert("$policy".to_string(), serde_json::Value::from(policy_json.to_string()));
        for (k, v) in body {
            attrs.insert((*k).to_string(), serde_json::Value::from((*v).to_string()));
        }
        exec.ctx.store.put_attrs(path, &attrs).expect("seed");
    }

    /// A refused bound `set` on an existing object answers a caller who may not read it as the free
    /// path does (`not-found`), so it cannot learn the object exists; a reader keeps `forbidden`.
    #[test]
    fn buffered_write_refusal_hides_an_unreadable_object_from_a_non_reader() {
        let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
        let exec = WasmtimeExecutor::new(store).expect("executor");
        let shared = BTreeMap::new();
        for (path, policy, reader_sees_forbidden) in [
            ("hidden/1", r#"{"read":["owner"],"write":["owner"]}"#, false),
            ("visible/1", r#"{"read":["public"],"write":["owner"]}"#, true),
        ] {
            put_protected(&exec, path, "alice", policy, &[("body", "v")]);
            let instance = exec.ctx.store.get_attrs(path).expect("attrs");
            let got = exec.ctx.buffered_prop_write_check(path, &instance, &shared, path, &bob(), "x", false);
            if reader_sees_forbidden {
                assert!(matches!(got, Err(Deny::Forbidden(_))), "{path}: a reader keeps forbidden");
            } else {
                assert!(
                    matches!(&got, Err(Deny::Refused { code, detail }) if code == "not-found" && detail == "object not found"),
                    "{path}: a non-reader is answered as if nothing were stored"
                );
            }
            assert!(
                matches!(
                    exec.ctx.buffered_prop_write_check(path, &instance, &shared, path, &alice(), "x", false),
                    Ok(false)
                ),
                "{path}: the owner still writes"
            );
        }
    }

    /// A declared instance property whose own ACL admits the caller is still gated by the object's
    /// `$policy.read`: the property ACL only narrows, so it cannot read around a denied object.
    #[test]
    fn object_get_at_declared_instance_property_obeys_object_read_policy() {
        let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
        let exec = WasmtimeExecutor::new(store).expect("executor");
        exec.ctx.registry.insert(
            "doc/1",
            "edit",
            verb_owned_by("alice", acl_pdef("title", PropScope::Instance, Subject::Public, Subject::Owner)),
        );
        put_protected(&exec, "doc/1", "alice", r#"{"read":["owner"]}"#, &[("title", "classified")]);
        assert_eq!(
            exec.ctx.object_get_at("doc/1", "title", &alice()).as_ref().and_then(|v| v.as_str()),
            Some("classified"),
            "the owner reads the declared property"
        );
        assert_eq!(
            exec.ctx.object_get_at("doc/1", "title", &bob()),
            None,
            "a caller the object's read policy denies gets nothing, despite a public property ACL"
        );
    }

    #[test]
    fn object_put_refuses_non_cases() {
        /// Review fix (#816): the `$` members stay strings on the embedding seam, and nothing is stored.
        fn object_put_refuses_non_string_dollar_members() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            let anon = Principal::anonymous();
            for (k, v) in [("$owner", serde_json::json!(5)), ("$policy", serde_json::json!({"read": ["public"]}))] {
                let path = format!("dollar/{}", &k[1..]);
                let r = exec.object_put(&path, &anon, BTreeMap::from([(k.to_string(), v)]), None);
                match r {
                    Err(InvokeError::Refused { code, .. }) => assert_eq!(code, "invalid-input", "{k}"),
                    other => panic!("[{k}] expected invalid-input, got {other:?}"),
                }
                assert!(exec.ctx.store.get_attrs(&path).map_or(true, |a| a.is_empty()), "[{k}] nothing stored");
            }
        }
        /// Review fix (#816, ADR-0136 D1): the typed CAS compares canonical values, not text.
        fn set_at_if_compares_typed_canonical_values() {
            use serde_json::json;
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            let anon = Principal::anonymous();
            use crate::wasm_exec::rest_act::plugin::object::PropertyValue as pv;
            let cases = [
                (json!(5), pv::Text("5".into()), false),
                (json!(5), pv::Json("5.0".into()), true),
                (json!({"a": 2, "b": 1}), pv::Json("{\"b\":1,\"a\":2}".into()), true),
                (json!("s"), pv::Json("\"s\"".into()), true),
            ];
            for (i, (stored, expected, matches)) in cases.into_iter().enumerate() {
                let path = format!("cas/{i}");
                exec.object_put(&path, &anon, BTreeMap::from([("v".to_string(), stored)]), None).expect("seed");
                let expected = crate::wasm_exec::value_in(expected).expect("expected parses");
                let r = exec.ctx.object_set_at_if(&path, "v", json!("next"), Some(expected), &anon, 0);
                if matches {
                    assert!(r.is_ok(), "[{i}] {r:?}");
                } else {
                    assert!(matches!(r, Err(InvokeError::PreconditionFailed(_))), "[{i}] {r:?}");
                }
            }
        }
        /// C1 (get-at): an object protected purely by `$policy.read:[owner]` is NOT
        /// readable through `object.get-at` by a non-owner — the capability now applies
        /// the same whole-object baseline the data plane does. The owner still reads it.
        fn get_at_honors_object_policy_read() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            put_protected(&exec, "vault/1", "alice", r#"{"read":["owner"]}"#, &[("body", "top secret")]);
            let anon = Principal::anonymous();
            // Before the C1 fix this leaked `top secret` to anyone via get-at.
            assert_eq!(
                exec.ctx.object_get_at("vault/1", "body", &anon),
                None,
                "non-owner read blocked by $policy.read"
            );
            assert_eq!(exec.ctx.object_get_at("vault/1", "body", &bob()), None, "another tenant blocked too");
            assert_eq!(
                exec.ctx.object_get_at("vault/1", "body", &alice()).as_ref().and_then(|v| v.as_str()),
                Some("top secret"),
                "the owner still reads it"
            );
        }
        crate::tests::test_support::run_cases!(
            object_put_refuses_non_string_dollar_members,
            set_at_if_compares_typed_canonical_values,
            get_at_honors_object_policy_read,
        );
    }

    #[test]
    fn buffered_read_honors_object_cases() {
        /// C1 (bound get): the buffered read applies the object `$policy.read` gate
        /// against the OBJECT's `$owner`, not the invoking verb's owner — so a verb
        /// bound to a foreign `$policy`-protected object cannot read its data.
        fn buffered_read_honors_object_policy_and_property_owner() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            // alice owns vault/1; an undeclared `body` plus a restrictive object policy.
            put_protected(&exec, "vault/1", "alice", r#"{"read":["owner"]}"#, &[("body", "top secret")]);
            let instance = exec.ctx.store.get_attrs("vault/1").expect("attrs");
            let shared = BTreeMap::new();
            let anon = Principal::anonymous();
            // A foreign verb's bound `get` (def-path "vault/1") cannot read the data.
            assert_eq!(
                exec.ctx.buffered_prop_read(
                    "vault/1",
                    &instance,
                    &shared,
                    &BTreeMap::new(),
                    "vault/1",
                    &anon,
                    "body",
                    false
                ),
                None,
                "object $policy.read gates the buffered read for a non-owner"
            );
            assert_eq!(
                exec.ctx
                    .buffered_prop_read(
                        "vault/1",
                        &instance,
                        &shared,
                        &BTreeMap::new(),
                        "vault/1",
                        &alice(),
                        "body",
                        false
                    )
                    .as_ref()
                    .and_then(|v| v.as_str()),
                Some("top secret"),
                "the owner reads it through the capability"
            );
        }
        /// C1 (registry-wide ACL): a property declared with `read:[owner]` by verb B
        /// (owned by alice) is honored even when a DIFFERENT verb reads it — the ACL is
        /// resolved registry-wide against B's owner, not the invoking verb's owner.
        fn buffered_read_resolves_property_acl_registry_wide() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            // Verb B (alice) declares `secret` read:owner on doc/1. The object is public.
            exec.ctx.registry.insert(
                "doc/1",
                "reveal",
                verb_owned_by("alice", acl_pdef("secret", PropScope::Instance, Subject::Owner, Subject::Owner)),
            );
            let mut attrs = BTreeMap::new();
            attrs.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
            attrs.insert("secret".to_string(), serde_json::Value::from("classified".to_string()));
            exec.ctx.store.put_attrs("doc/1", &attrs).expect("seed");
            let instance = exec.ctx.store.get_attrs("doc/1").expect("attrs");
            let shared = BTreeMap::new();
            // bob's bound get on doc/1 (some other verb, def-path doc/1) must obey B's
            // owner-only ACL — bob is not the object's `$owner`, so None.
            assert_eq!(
                exec.ctx.buffered_prop_read(
                    "doc/1",
                    &instance,
                    &shared,
                    &BTreeMap::new(),
                    "doc/1",
                    &bob(),
                    "secret",
                    false
                ),
                None,
                "another verb's read:owner ACL is honored registry-wide"
            );
            assert_eq!(
                exec.ctx
                    .buffered_prop_read(
                        "doc/1",
                        &instance,
                        &shared,
                        &BTreeMap::new(),
                        "doc/1",
                        &alice(),
                        "secret",
                        false
                    )
                    .as_ref()
                    .and_then(|v| v.as_str()),
                Some("classified"),
                "the object's `$owner` reads it"
            );
        }
        /// C1 (bound set): an UNDECLARED property write is gated by the object-level
        /// `$policy.write` using the object's `$owner` — a foreign caller cannot write
        /// undeclared props on a victim object — while first-writer-owns still holds for
        /// an unowned object.
        fn buffered_write_gates_undeclared_on_object_policy() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            put_protected(&exec, "vault/1", "alice", r#"{"read":["public"],"write":["owner"]}"#, &[("body", "v")]);
            let instance = exec.ctx.store.get_attrs("vault/1").expect("attrs");
            let shared = BTreeMap::new();
            // bob may NOT write an undeclared prop on alice's object (default-ACL bypass).
            assert!(
                matches!(
                    exec.ctx.buffered_prop_write_check("vault/1", &instance, &shared, "vault/1", &bob(), "x", false),
                    Err(Deny::Forbidden(_))
                ),
                "undeclared write blocked by object $policy.write"
            );
            // alice (owner) may.
            assert!(matches!(
                exec.ctx.buffered_prop_write_check("vault/1", &instance, &shared, "vault/1", &alice(), "x", false),
                Ok(false)
            ));
            // First-writer-owns: an UNOWNED object (no `$owner`) admits the first writer.
            let empty = BTreeMap::new();
            assert!(matches!(
                exec.ctx.buffered_prop_write_check("fresh/1", &empty, &shared, "fresh/1", &bob(), "x", false),
                Ok(false)
            ));
        }
        crate::tests::test_support::run_cases!(
            buffered_read_honors_object_policy_and_property_owner,
            buffered_read_resolves_property_acl_registry_wide,
            buffered_write_gates_undeclared_on_object_policy,
        );
    }

    #[test]
    fn buffered_write_honors_declared_cases() {
        /// C1 (bound set, declared ACL): a property declared `write:[owner]` is enforced
        /// registry-wide, with `owner` resolving to the object's `$owner` — a foreign verb
        /// cannot overwrite it even though it didn't declare it.
        fn buffered_write_honors_declared_property_acl() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            exec.ctx.registry.insert(
                "doc/1",
                "edit",
                verb_owned_by("alice", acl_pdef("title", PropScope::Instance, Subject::Public, Subject::Owner)),
            );
            put_protected(&exec, "doc/1", "alice", r#"{"read":["public"]}"#, &[]);
            let instance = exec.ctx.store.get_attrs("doc/1").expect("attrs");
            let shared = BTreeMap::new();
            assert!(
                matches!(
                    exec.ctx.buffered_prop_write_check("doc/1", &instance, &shared, "doc/1", &bob(), "title", false),
                    Err(Deny::Forbidden(_))
                ),
                "declared write:owner ACL is honored for a non-owner verb"
            );
            assert!(matches!(
                exec.ctx.buffered_prop_write_check("doc/1", &instance, &shared, "doc/1", &alice(), "title", false),
                Ok(false)
            ));
        }
        /// A shared member another verb declares, with a default and no stored `@shared`
        /// value, reads absent through the bound `get`; the default never applies to
        /// shared state (ADR-0040).
        fn buffered_read_foreign_shared_default_is_absent() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            let mut d = acl_pdef("tally", PropScope::Shared, Subject::Public, Subject::Public);
            d.default = Some(serde_json::json!(0));
            exec.ctx.registry.insert("doc/1", "edit", verb_owned_by("alice", d));
            let mut attrs = BTreeMap::new();
            attrs.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
            exec.ctx.store.put_attrs("doc/1", &attrs).expect("seed");
            let instance = exec.ctx.store.get_attrs("doc/1").expect("attrs");
            // def_path names a different verb, so the foreign-shared arm runs.
            assert_eq!(
                exec.ctx.buffered_prop_read(
                    "doc/1",
                    &instance,
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    "other/1",
                    &alice(),
                    "tally",
                    false
                ),
                None
            );
            // control: a stored foreign value is still returned
            let mut sh = BTreeMap::new();
            sh.insert("tally".to_string(), serde_json::json!(3));
            exec.ctx.store.put_attrs("@shared/doc/1", &sh).expect("seed shared");
            assert_eq!(
                exec.ctx.buffered_prop_read(
                    "doc/1",
                    &instance,
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    "other/1",
                    &alice(),
                    "tally",
                    false
                ),
                Some(serde_json::json!(3))
            );
        }
        /// ADR-0042 (`prop:` per-instance matcher) on the CAPABILITY path: a property
        /// declared `read:[prop:for]` is readable through the buffered `get` only by
        /// the subject the instance's `for` value names — same decision as the data
        /// plane, so a verb can't be used to bypass the addressee gate.
        fn buffered_read_honors_prop_matcher() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            exec.ctx.registry.insert(
                "mail/1",
                "probe",
                verb_owned_by(
                    "alice",
                    acl_pdef("body", PropScope::Instance, Subject::parse("prop:for"), Subject::Public),
                ),
            );
            let mut attrs = BTreeMap::new();
            attrs.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
            attrs.insert("for".to_string(), serde_json::Value::from("bob".to_string()));
            attrs.insert("body".to_string(), serde_json::Value::from("meet at dawn".to_string()));
            // Everyone reads the object, so the property's own list alone decides `body`.
            attrs.insert("$policy".to_string(), serde_json::Value::from(r#"{"read":["public"]}"#));
            exec.ctx.store.put_attrs("mail/1", &attrs).expect("seed");
            let instance = exec.ctx.store.get_attrs("mail/1").expect("attrs");
            let shared = BTreeMap::new();
            assert_eq!(
                exec.ctx
                    .buffered_prop_read("mail/1", &instance, &shared, &BTreeMap::new(), "mail/1", &bob(), "body", false)
                    .as_ref()
                    .and_then(|v| v.as_str()),
                Some("meet at dawn"),
                "the addressee the instance names reads it through the capability"
            );
            assert_eq!(
                exec.ctx.buffered_prop_read(
                    "mail/1",
                    &instance,
                    &shared,
                    &BTreeMap::new(),
                    "mail/1",
                    &alice(),
                    "body",
                    false
                ),
                None,
                "even the declaring owner is not admitted by prop:for alone (no owner matcher in the list)"
            );
            assert_eq!(
                exec.ctx.buffered_prop_read(
                    "mail/1",
                    &instance,
                    &shared,
                    &BTreeMap::new(),
                    "mail/1",
                    &Principal::anonymous(),
                    "body",
                    false
                ),
                None,
                "anonymous never matches prop: (fail closed)"
            );
        }
        crate::tests::test_support::run_cases!(
            buffered_write_honors_declared_property_acl,
            buffered_read_foreign_shared_default_is_absent,
            buffered_read_honors_prop_matcher,
        );
    }

    /// The demo component bytes, or `None` (skip) if the example isn't built.
    fn demo_component() -> Option<Vec<u8>> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()?
            .join("examples/demo/target/wasm32-wasip1/release/demo.wasm");
        std::fs::read(p).ok()
    }

    /// A SECOND, distinct component (word-count) — for tests that need two
    /// different code bodies at the same route (ADR-0089's history/rollback
    /// cases). `None` (skip) if the example isn't built.
    fn word_count_component() -> Option<Vec<u8>> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()?
            .join("examples/word-count/target/wasm32-wasip1/release/word_count.wasm");
        std::fs::read(p).ok()
    }

    /// The shared JS interpreter runner component (ADR-0024), or `None` (skip)
    /// if the example isn't built — for source-language rollback tests
    /// (ADR-0089).
    fn js_runner_component() -> Option<Vec<u8>> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()?
            .join("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
        std::fs::read(p).ok()
    }

    fn deploy_opts() -> crate::wasm_exec::DeployOptions {
        crate::wasm_exec::DeployOptions {
            http: None,
            kind: VerbKind::Action,
            limits: Limits::default(),
            allowed_calls: HashSet::new(),
            source_media_type: "application/wasm".to_string(),
            policy: Policy::default_for("anonymous"),
            grant_compose: true,
            grant_data: true,
            grant_event: true,
            grant_llm: true,
            produces: None,
            description: None,
            requires: Vec::new(),
            schemas: Default::default(),
            runs_as_owner: false,
            invoker_grant: false,
            paused: false,
            deployed_by: None,
            stamp: Default::default(),
        }
    }

    #[test]
    fn buffered_access_owner_happy_cases() {
        /// The owner's own object is fully usable through the capability (no regression):
        /// anonymous-owned object, anonymous caller reads/writes undeclared props.
        fn buffered_access_owner_happy_path() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            let anon = Principal::anonymous();
            let mut attrs = BTreeMap::new();
            attrs.insert("$owner".to_string(), serde_json::Value::from("anonymous".to_string()));
            attrs.insert("note".to_string(), serde_json::Value::from("hi".to_string()));
            exec.ctx.store.put_attrs("notes/1", &attrs).expect("seed");
            let instance = exec.ctx.store.get_attrs("notes/1").expect("attrs");
            let shared = BTreeMap::new();
            assert_eq!(
                exec.ctx
                    .buffered_prop_read(
                        "notes/1",
                        &instance,
                        &shared,
                        &BTreeMap::new(),
                        "notes/1",
                        &anon,
                        "note",
                        false
                    )
                    .as_ref()
                    .and_then(|v| v.as_str()),
                Some("hi"),
            );
            assert!(matches!(
                exec.ctx.buffered_prop_write_check("notes/1", &instance, &shared, "notes/1", &anon, "note", false),
                Ok(false)
            ));
        }
        /// Cross-node control-plane sync (ADR-0050): a verb deployed/removed on a PEER
        /// (here, a second executor over the SAME store) is invisible to this node's
        /// in-memory registry until `reload_route`/`reload_all` re-reads the shared store.
        /// This is exactly what the PostgreSQL deployment LISTEN loop drives; the store
        /// sharing stands in for the cross-node DB.
        fn reload_route_and_reload_all_converge_a_peer_change() {
            let demo = match demo_component() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Demo,
                        "demo.wasm",
                    );
                    return;
                }
            };
            // node A and node B share ONE store (the stand-in for a shared Postgres).
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let node_a = WasmtimeExecutor::new(store.clone()).expect("node A");
            let node_b = WasmtimeExecutor::new(store).expect("node B");

            // A deploys; B's registry is built and does NOT see it yet.
            node_a.deploy("widgets/{id}:poke", &demo, deploy_opts()).expect("deploy on A");
            assert_eq!(node_a.resolve_kind("widgets/7:poke"), Some(VerbKind::Action));
            assert!(node_b.resolve_kind("widgets/7:poke").is_none(), "B is stale before reload");

            // A single-route reload converges B (the per-notification path).
            node_b.reload_route("widgets/{id}:poke");
            assert_eq!(
                node_b.resolve_kind("widgets/7:poke"),
                Some(VerbKind::Action),
                "reload_route picks up the peer's deploy"
            );

            // A removes it; B still resolves the stale entry until it reloads.
            assert!(matches!(node_a.remove("widgets/{id}:poke"), Some(Ok(()))));
            assert!(node_b.resolve_kind("widgets/7:poke").is_some(), "B still stale before reload");
            node_b.reload_route("widgets/{id}:poke");
            assert!(node_b.resolve_kind("widgets/7:poke").is_none(), "reload_route drops a route the peer removed");

            // reload_all reconciles in bulk: a fresh deploy appears, and an entry the
            // store no longer has is dropped even without a per-route signal.
            node_a.deploy("gadgets:run", &demo, deploy_opts()).expect("redeploy on A");
            // Inject a phantom directly into B's registry that the store never had.
            node_b.ctx.registry.insert("ghost", "boo", verb_with_prop(inherit_pdef("x", "y")));
            node_b.reload_all();
            assert_eq!(node_b.resolve_kind("gadgets:run"), Some(VerbKind::Action), "reload_all adds");
            assert!(node_b.resolve_kind("ghost:boo").is_none(), "reload_all drops store-absent entries");
        }
        /// restact#580 (d): a reconcile converges the registry on the store, and a verb that
        /// is in the store is never dropped from the registry. A deploy on this node that commits
        /// and indexes after the reconcile read its snapshot must survive the reconcile; an entry
        /// the store never had is still dropped.
        fn reload_all_keeps_a_verb_deployed_after_its_snapshot() {
            let demo = match demo_component() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Demo,
                        "demo.wasm",
                    );
                    return;
                }
            };
            let store = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
            let node = Arc::new(WasmtimeExecutor::new(store.clone()).expect("node"));
            node.deploy("early:run", &demo, deploy_opts()).expect("early deploy");
            node.ctx.registry.insert("ghost", "boo", verb_with_prop(inherit_pdef("x", "y")));

            let racer = node.clone();
            let racer_demo = demo.clone();
            store.after_next_deployments_snapshot(Box::new(move || {
                racer.deploy("late:run", &racer_demo, deploy_opts()).expect("deploy racing the reconcile");
            }));
            node.reload_all();

            assert_eq!(store.snapshot_hooks_run(), 1, "the racing deploy must have run inside the reconcile");
            assert!(
                store.deployments().expect("store").iter().any(|r| r.route == "late:run"),
                "the racing deploy is in the store"
            );
            assert_eq!(
                node.resolve_kind("late:run"),
                Some(VerbKind::Action),
                "a verb that is in the store must not be dropped by a concurrent reconcile"
            );
            assert_eq!(node.resolve_kind("early:run"), Some(VerbKind::Action));
            assert!(node.resolve_kind("ghost:boo").is_none(), "an entry the store never had is still dropped");
        }
        crate::tests::test_support::run_cases!(
            buffered_access_owner_happy_path,
            reload_route_and_reload_all_converge_a_peer_change,
            reload_all_keeps_a_verb_deployed_after_its_snapshot,
        );
    }

    #[test]
    fn reload_all_cases() {
        /// restact#579/#580: read-your-writes on the writing node. A policy change and a removal
        /// that complete after a reconcile read its snapshot are not undone by that (older)
        /// snapshot when the reconcile applies it.
        fn reload_all_does_not_undo_a_local_write_made_after_its_snapshot() {
            let demo = match demo_component() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Demo,
                        "demo.wasm",
                    );
                    return;
                }
            };
            let store = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
            let node = Arc::new(WasmtimeExecutor::new(store.clone()).expect("node"));
            node.deploy("pol:run", &demo, deploy_opts()).expect("deploy pol");
            node.deploy("gone:run", &demo, deploy_opts()).expect("deploy gone");
            assert!(!node.verb_policy("pol:run").expect("policy").execute.is_empty());

            let racer = node.clone();
            let racer_demo = demo.clone();
            store.after_next_deployments_snapshot(Box::new(move || {
                let mut o = deploy_opts();
                o.policy.execute.clear();
                racer.deploy("pol:run", &racer_demo, o).expect("policy change racing the reconcile");
                racer.remove("gone:run").expect("known").expect("removed");
            }));
            node.reload_all();

            assert_eq!(store.snapshot_hooks_run(), 1);
            assert!(
                node.verb_policy("pol:run").expect("policy").execute.is_empty(),
                "an older snapshot must not restore a policy this node has since changed"
            );
            assert!(node.resolve_kind("gone:run").is_none(), "an older snapshot must not resurrect a removed verb");
        }
        /// A local removal is not undone by a reload that read the store before the removal
        /// (the single-route reload path).
        fn reload_route_does_not_undo_a_local_removal() {
            let demo = match demo_component() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Demo,
                        "demo.wasm",
                    );
                    return;
                }
            };
            let store = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
            let node = Arc::new(WasmtimeExecutor::new(store.clone()).expect("node"));
            node.deploy("gone:run", &demo, deploy_opts()).expect("deploy");
            let racer = node.clone();
            store.after_next_deployments_snapshot(Box::new(move || {
                racer.remove("gone:run").expect("known").expect("removed");
            }));
            node.reload_route("gone:run");
            assert_eq!(store.snapshot_hooks_run(), 1);
            assert!(
                node.resolve_kind("gone:run").is_none(),
                "a reload re-added a verb this node removed after its read"
            );
        }
        /// A removal that lands between a reconcile's snapshot and its insert (during the code
        /// blob read of a changed record) is not undone.
        fn reload_all_does_not_undo_a_removal_during_its_blob_read() {
            let demo = match demo_component() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Demo,
                        "demo.wasm",
                    );
                    return;
                }
            };
            let other = match word_count_component() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Demo,
                        "word_count.wasm",
                    );
                    return;
                }
            };
            let store = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
            let node_a = Arc::new(WasmtimeExecutor::new(store.clone()).expect("a"));
            node_a.deploy("gone:run", &demo, deploy_opts()).expect("deploy");
            let node_b = Arc::new(WasmtimeExecutor::new(store.clone()).expect("b"));
            node_b.reload_route("gone:run");
            assert!(node_b.resolve_kind("gone:run").is_some());
            // The peer ships new code, so B's reconcile must read the new blob.
            node_a.deploy("gone:run", &other, deploy_opts()).expect("redeploy");
            let racer = node_b.clone();
            store.after_next_get_blob(Box::new(move || {
                racer.remove("gone:run").expect("known").expect("removed");
            }));
            node_b.reload_all();
            assert!(
                node_b.resolve_kind("gone:run").is_none(),
                "reload_all re-added a verb removed during the reconcile"
            );
        }
        crate::tests::test_support::run_cases!(
            reload_all_does_not_undo_a_local_write_made_after_its_snapshot,
            reload_route_does_not_undo_a_local_removal,
            reload_all_does_not_undo_a_removal_during_its_blob_read,
        );
    }

    #[test]
    fn reload_all_skips_cases() {
        /// A reconcile of a record whose code the node already runs reads no blob, and still
        /// applies the record's changed policy.
        fn reload_all_skips_the_blob_read_for_unchanged_code() {
            let demo = match demo_component() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Demo,
                        "demo.wasm",
                    );
                    return;
                }
            };
            let store = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
            let node_a = Arc::new(WasmtimeExecutor::new(store.clone()).expect("a"));
            node_a.deploy("same:run", &demo, deploy_opts()).expect("deploy");
            let node_b = Arc::new(WasmtimeExecutor::new(store.clone()).expect("b"));
            node_b.reload_all();
            assert!(node_b.resolve_kind("same:run").is_some());
            let reads = store.blob_reads();
            node_b.reload_all();
            assert_eq!(store.blob_reads(), reads, "an unchanged record must not re-read its code");
            let mut o = deploy_opts();
            o.policy.execute.clear();
            node_a.deploy("same:run", &demo, o).expect("policy change");
            let reads = store.blob_reads();
            node_b.reload_all();
            assert!(node_b.verb_policy("same:run").unwrap().execute.is_empty(), "the policy change is applied");
            assert_eq!(store.blob_reads(), reads, "a policy-only change must not re-read its code");
        }
        /// The same-code shortcut also covers a record whose persisted `imports` is empty (a
        /// component with no imports): no blob read, and the route still resolves after reload.
        fn reload_all_skips_the_blob_read_for_unchanged_no_import_code() {
            let bytes = crate::tests::link_at_deploy_tests::verb_component("");
            let store = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
            let node_a = Arc::new(WasmtimeExecutor::new(store.clone()).expect("a"));
            node_a.deploy("noimp:run", &bytes, deploy_opts()).expect("deploy");
            let rec =
                store.deployments().expect("records").into_iter().find(|r| r.route == "noimp:run").expect("record");
            assert!(rec.imports.is_empty(), "the fixture component imports nothing");
            let node_b = Arc::new(WasmtimeExecutor::new(store.clone()).expect("b"));
            node_b.reload_all();
            assert!(node_b.resolve_kind("noimp:run").is_some());
            let reads = store.blob_reads();
            node_b.reload_all();
            assert_eq!(store.blob_reads(), reads, "an unchanged no-import record must not re-read its code");
            assert!(node_b.resolve_kind("noimp:run").is_some(), "the route still resolves after reload");
        }
        /// Reconciles are serialized: a periodic reconcile that began with an older snapshot cannot
        /// outrank, or be outranked by, a peer-notification reload of a newer record.
        fn a_concurrent_reconcile_does_not_suppress_a_peer_policy_change() {
            use std::sync::mpsc::channel;
            let demo = match demo_component() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Demo,
                        "demo.wasm",
                    );
                    return;
                }
            };
            let store = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
            let node_a = Arc::new(WasmtimeExecutor::new(store.clone()).expect("a"));
            node_a.deploy("pol:run", &demo, deploy_opts()).expect("deploy");
            let node_b = Arc::new(WasmtimeExecutor::new(store.clone()).expect("b"));
            assert!(!node_b.verb_policy("pol:run").unwrap().execute.is_empty());
            let (snap_tx, snap_rx) = channel::<()>();
            let (go_tx, go_rx) = channel::<()>();
            // B's periodic reconcile: pause after its snapshot, until the route reload has read the
            // newer record (or, if reconciles are serialized, a short wait elapses).
            store.after_next_deployments_snapshot(Box::new(move || {
                let _ = snap_tx.send(());
                let _ = go_rx.recv_timeout(std::time::Duration::from_millis(600));
            }));
            let periodic = node_b.clone();
            let t = std::thread::spawn(move || periodic.reload_all());
            snap_rx.recv().expect("snapshot taken");
            // The peer revokes execute after the periodic snapshot.
            let mut o = deploy_opts();
            o.policy.execute.clear();
            node_a.deploy("pol:run", &demo, o).expect("peer revoke");
            // B's NOTIFY-driven reload reads the new record; at that store read the periodic
            // reconcile is released to apply its older snapshot. With reconciles serialized the
            // reload waits for the lock and this hook runs only after the periodic one is done.
            // Coupling: `reload_route` reads the record through the default `Store::deployment`, which
            // filters `deployments()`, so this hook fires on that read. The count assert below keeps
            // the test from passing vacuously if that path changes.
            store.after_next_deployments_snapshot(Box::new(move || {
                let _ = go_tx.send(());
                std::thread::sleep(std::time::Duration::from_millis(300));
            }));
            node_b.reload_route("pol:run");
            t.join().expect("periodic");
            assert_eq!(store.snapshot_hooks_run(), 2, "both the periodic and the route reload hooks must have run");
            assert!(store.deployment("pol:run").unwrap().unwrap().execute.is_empty());
            assert!(
                node_b.verb_policy("pol:run").unwrap().execute.is_empty(),
                "the peer's revoke was suppressed by a concurrent reconcile's older snapshot"
            );
        }
        crate::tests::test_support::run_cases!(
            reload_all_skips_the_blob_read_for_unchanged_code,
            reload_all_skips_the_blob_read_for_unchanged_no_import_code,
            a_concurrent_reconcile_does_not_suppress_a_peer_policy_change,
        );
    }

    #[test]
    fn reset_shuts_cases() {
        /// The operator reset holds the reconcile lock from the registry clear through the wipe: a
        /// reconcile started in between waits, so it cannot re-add a verb from the not-yet-wiped store.
        fn reset_shuts_out_a_reconcile_between_the_clear_and_the_wipe() {
            let demo = match demo_component() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Demo,
                        "demo.wasm",
                    );
                    return;
                }
            };
            let store = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
            let node = Arc::new(WasmtimeExecutor::new(store.clone()).expect("node"));
            node.deploy("wipe:run", &demo, deploy_opts()).expect("deploy");
            let seen = Arc::new(std::sync::Mutex::new(None::<bool>));
            let (hook_node, hook_seen) = (node.clone(), seen.clone());
            let reconciler = Arc::new(std::sync::Mutex::new(None));
            let hook_slot = reconciler.clone();
            store.before_next_wipe(Box::new(move || {
                // The registry is cleared and the store is not yet wiped. Start a reconcile and give
                // it time to read the store; it must not have re-added the verb.
                let r = hook_node.clone();
                *hook_slot.lock().unwrap() = Some(std::thread::spawn(move || r.reload_all()));
                std::thread::sleep(std::time::Duration::from_millis(500));
                *hook_seen.lock().unwrap() = Some(hook_node.resolve_kind("wipe:run").is_some());
            }));
            node.reset().expect("reset");
            let handle = reconciler.lock().unwrap().take().expect("the wipe hook ran");
            handle.join().expect("reconcile");
            assert_eq!(
                *seen.lock().unwrap(),
                Some(false),
                "a reconcile re-added a verb between the clear and the wipe"
            );
            assert!(node.resolve_kind("wipe:run").is_none(), "the verb is back after the reset");
        }
        /// ADR-0089 D4: `rollback` routes through `deploy` — the SAME persist +
        /// `registry.insert` + `notify_registry_change` path an ordinary redeploy
        /// takes (D4's own text: "a direct write would leave PG peer nodes serving
        /// old code"). Proven the same way `reload_route_and_reload_all_converge_a_
        /// peer_change` proves it for an ordinary deploy: node A rolls back, and
        /// node B — sharing A's store, standing in for a PostgreSQL peer — picks up
        /// the SAME durable record (the rolled-back sha256) once it reloads.
        fn rollback_on_one_node_is_visible_to_a_peer_after_reload_route() {
            let demo = match demo_component() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Demo,
                        "demo.wasm",
                    );
                    return;
                }
            };
            let wc = match word_count_component() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Demo,
                        "word_count.wasm",
                    );
                    return;
                }
            };
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let node_a = WasmtimeExecutor::new(store.clone()).expect("node A");
            let node_b = WasmtimeExecutor::new(store).expect("node B");

            node_a.deploy("gizmos:run", &demo, deploy_opts()).expect("deploy v1 on A");
            let demo_sha = crate::store::sha256_hex(&demo);
            node_a.deploy("gizmos:run", &wc, deploy_opts()).expect("deploy v2 (code change) on A");
            let wc_sha = crate::store::sha256_hex(&wc);
            assert_eq!(node_a.verb_code("gizmos:run").map(|(_, sha)| sha), Some(wc_sha.clone()));

            // B is stale until it reloads (same convergence contract as a plain deploy).
            node_b.reload_route("gizmos:run");
            assert_eq!(node_b.verb_code("gizmos:run").map(|(_, sha)| sha), Some(wc_sha));

            // A rolls back to v1 (demo) — this MUST persist + notify exactly like a
            // redeploy, or B would never converge on it below.
            let result = node_a
                .rollback("gizmos:run", &demo_sha, None, None, Some("alice".to_string()), None, None)
                .expect("rollback finds the existing verb")
                .expect("rollback succeeds: the target is a valid history entry");
            assert_eq!(result.sha256, demo_sha);
            assert_eq!(node_a.verb_code("gizmos:run").map(|(_, sha)| sha), Some(demo_sha.clone()));

            // B is stale immediately after A's rollback...
            assert_ne!(
                node_b.verb_code("gizmos:run").map(|(_, sha)| sha),
                Some(demo_sha.clone()),
                "B has not reloaded yet"
            );
            // ...and converges once it does — proving the rollback's durable write
            // is the SAME one the cross-node reload path reads, exactly like an
            // ordinary redeploy's.
            node_b.reload_route("gizmos:run");
            assert_eq!(
                node_b.verb_code("gizmos:run").map(|(_, sha)| sha),
                Some(demo_sha),
                "reload_route picks up the peer's rollback"
            );
        }
        /// PR #71 security review item 4 — the "never resurrect a retired
        /// runner" rule (ADR-0089 D4) was ASSERTED but never actually TESTED:
        /// the existing HTTP-level source-rollback test only had ONE runner
        /// registered, so "current runner" and "the entry's own runner sha256"
        /// necessarily coincided and could never distinguish "reads the current
        /// registration" from "reads (and happens to match) the entry's stashed
        /// sha256". Proven directly here: corrupt the stored history entry's
        /// `sha256` (the runner hash at supersession time) to a value that names
        /// NO blob anywhere in the store, then roll back to it by echoing that
        /// exact (bogus) triple. If the source branch of `rollback` ever called
        /// `get_blob` on `target.sha256`, this fails loud; it must instead
        /// succeed — proving the source branch reads only `source_sha256` +
        /// `source_media_type` and resolves the runner through the CURRENT
        /// registration, never through the entry's own (retired) one.
        fn rollback_source_never_reads_the_entrys_runner_sha256() {
            let js_runner = match js_runner_component() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Js,
                        "js-runner.wasm",
                    );
                    return;
                }
            };
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store.clone()).expect("exec");
            exec.register_script_runtime("text/javascript", &js_runner).expect("register runner");

            let v1_src: &[u8] = b"function invoke(i){ return \"v1\"; }";
            let v2_src: &[u8] = b"function invoke(i){ return \"v2\"; }";
            let src_opts =
                crate::wasm_exec::DeployOptions { source_media_type: "text/javascript".to_string(), ..deploy_opts() };
            exec.deploy_source("rb:src", v1_src, src_opts.clone()).expect("deploy v1");
            let v1_source_sha = crate::store::sha256_hex(v1_src);
            exec.deploy_source("rb:src", v2_src, src_opts).expect("deploy v2 (code change)");

            // Corrupt the stored history entry's runner sha256 to a value that
            // names NO blob anywhere in the store.
            let mut rec = store.deployment("rb:src").unwrap().expect("record exists");
            assert_eq!(rec.history.len(), 1);
            assert_eq!(rec.history[0].source_sha256.as_deref(), Some(v1_source_sha.as_str()));
            let bogus_runner_sha = "f".repeat(64);
            rec.history[0].sha256 = bogus_runner_sha.clone();
            store.put_deployment(&rec).expect("persist the corrupted entry");
            assert!(store.blob_unbounded(&bogus_runner_sha).unwrap().is_none(), "the bogus sha256 truly names no blob");

            // Roll back, echoing the (bogus) sha256 the corrupted entry now
            // carries — if the source branch ever called
            // get_blob(target.sha256), this panics via .expect() below.
            let info = exec
                .rollback("rb:src", &bogus_runner_sha, Some(&v1_source_sha), Some("text/javascript"), None, None, None)
                .expect("rollback finds the existing verb")
                .expect("rollback succeeds without ever reading the entry's (bogus) runner sha256");
            // deploy_source reports the SOURCE hash (v1's), confirming the rebind
            // actually landed v1's source, not a no-op.
            assert_eq!(info.sha256, v1_source_sha);
            assert_eq!(
                exec.verb_source("rb:src").map(|(_, sha, _)| sha),
                Some(v1_source_sha),
                "the live record now binds v1's source"
            );
            assert_eq!(
                exec.invoke("rb:src", None, &Principal::anonymous(), b"x".to_vec()).ok(),
                Some(b"v1".to_vec()),
                "behavior is genuinely restored, not just a status success"
            );
        }
        crate::tests::test_support::run_cases!(
            reset_shuts_out_a_reconcile_between_the_clear_and_the_wipe,
            rollback_on_one_node_is_visible_to_a_peer_after_reload_route,
            rollback_source_never_reads_the_entrys_runner_sha256,
        );
    }

    // ---- ADR-0061: atomic conditional writes (If-Match) + per-property CAS -------

    /// The object's current tag (ADR-0148 D6), from one snapshot with the readable map.
    fn etag_of(exec: &WasmtimeExecutor, path: &str, who: &Principal) -> String {
        exec.ctx()
            .read_object_tagged_checked(path, who)
            .expect("no fault")
            .map(|(_, tag)| tag)
            .expect("a readable object")
    }

    #[test]
    fn rollback_wasm_target_cases() {
        /// PR #71 security review item 9: rolling back a CURRENTLY source-backed
        /// verb to an OLDER wasm entry (a route that started wasm, was later
        /// redeployed as source, and now rolls back to its pre-source history)
        /// must leave `source_media_type: "application/wasm"` alongside the
        /// (correctly reset) `source_sha256: None` — not a stale leftover of the
        /// CURRENT live registration's media type (e.g. `"text/javascript"`),
        /// which the wasm branch of `rollback` must not copy forward from `dv`
        /// unconditionally.
        fn rollback_wasm_target_of_a_source_backed_verb_clears_source_media_type() {
            let demo = match demo_component() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Demo,
                        "demo.wasm",
                    );
                    return;
                }
            };
            let js_runner = match js_runner_component() {
                Some(b) => b,
                None => {
                    crate::tests::require_artifact::missing(
                        crate::tests::require_artifact::Artifact::Js,
                        "js-runner.wasm",
                    );
                    return;
                }
            };
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store.clone()).expect("exec");
            exec.register_script_runtime("text/javascript", &js_runner).expect("register runner");

            // v1: wasm.
            exec.deploy("rb:mixed", &demo, deploy_opts()).expect("deploy v1 (wasm)");
            let demo_sha = crate::store::sha256_hex(&demo);

            // v2: a code-shape change to source, at the SAME route — pushes the
            // wasm v1 into history with source_sha256: None.
            let src_opts =
                crate::wasm_exec::DeployOptions { source_media_type: "text/javascript".to_string(), ..deploy_opts() };
            exec.deploy_source("rb:mixed", b"function invoke(i){ return \"v2\"; }", src_opts)
                .expect("deploy v2 (source)");
            let rec = store.deployment("rb:mixed").unwrap().expect("record exists");
            assert!(rec.source_sha256.is_some(), "the live registration is now source-backed");
            assert_eq!(rec.history.len(), 1);
            assert_eq!(rec.history[0].sha256, demo_sha);
            assert_eq!(rec.history[0].source_sha256, None, "the v1 entry is a wasm entry");

            // Roll back to v1 (wasm) — the CURRENT live registration is source-backed
            // (source_media_type "text/javascript") right up until this call.
            exec.rollback("rb:mixed", &demo_sha, None, None, None, None, None)
                .expect("rollback finds the verb")
                .expect("rollback to the wasm entry succeeds");

            let after = store.deployment("rb:mixed").unwrap().expect("record still exists");
            assert_eq!(after.source_sha256, None, "wasm target: source_sha256 correctly cleared");
            assert_eq!(
                after.source_media_type, "application/wasm",
                "wasm target: source_media_type must NOT be left at the prior live \
                 registration's \"text/javascript\" — that pairs None with a lie"
            );
        }
        /// A blob object that later gains a JSON member keeps a blob-basis tag, so the tag
        /// `read_object_tagged_checked` returns is the one `GET` serves and a ledger `IfMatch` commits.
        fn read_object_tagged_on_a_blob_object_matches_the_get_tag_and_satisfies_if_match() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            let anon = Principal::anonymous();
            exec.object_put_blob("bl/1", &anon, "image/png", vec![1, 2, 3], None).expect("blob put");
            let mut m = BTreeMap::new();
            m.insert("note".to_string(), serde_json::Value::from("x".to_string()));
            exec.object_put("bl/1", &anon, m, None).expect("member put onto the blob object");
            let (_, tag) = exec.ctx().read_object_tagged_checked("bl/1", &anon).expect("no fault").expect("readable");
            match crate::Executor::object_get_repr(&exec, "bl/1", &anon) {
                crate::executors::ObjectRepr::Binary { etag, .. } => assert_eq!(tag, etag),
                _ => panic!("expected the binary representation"),
            }
            let mut n = BTreeMap::new();
            n.insert("note".to_string(), serde_json::Value::from("y".to_string()));
            exec.ctx()
                .write_host_row("bl/1", &anon, n, Some(WritePrecondition::IfMatch(tag)))
                .expect("IfMatch on its own tag commits");
        }
        /// A matching `If-Match` commits; a stale one is refused with `PreconditionFailed`
        /// (412), evaluated under the write lock — the atomic-conditional guarantee.
        fn object_put_if_match_atomic_matches_and_refuses_stale() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            let anon = Principal::anonymous();
            let mut a = BTreeMap::new();
            a.insert("v".to_string(), serde_json::Value::from("1".to_string()));
            exec.object_put("box/1", &anon, a, None).expect("initial put");
            let good = etag_of(&exec, "box/1", &anon);

            // A matching validator commits.
            let mut b = BTreeMap::new();
            b.insert("v".to_string(), serde_json::Value::from("2".to_string()));
            exec.object_put("box/1", &anon, b, Some(crate::Preconditions::if_match_value(&good)))
                .expect("matching If-Match commits");
            assert_eq!(exec.object_get("box/1", &anon).unwrap().str_of("v"), Some("2"));

            // The old validator is now stale → 412, and the write is NOT applied.
            let mut c = BTreeMap::new();
            c.insert("v".to_string(), serde_json::Value::from("3".to_string()));
            let err =
                exec.object_put("box/1", &anon, c, Some(crate::Preconditions::if_match_value(&good))).unwrap_err();
            assert!(
                matches!(err, InvokeError::PreconditionFailed(_)),
                "stale If-Match → PreconditionFailed, got {err:?}"
            );
            assert_eq!(
                exec.object_get("box/1", &anon).unwrap().str_of("v"),
                Some("2"),
                "the refused conditional write left state untouched"
            );

            // `If-Match: *` on an existing object succeeds; on an absent one → 412.
            let mut d = BTreeMap::new();
            d.insert("v".to_string(), serde_json::Value::from("4".to_string()));
            exec.object_put("box/1", &anon, d, Some(crate::Preconditions::if_match_value("*")))
                .expect("* matches existing");
            let mut e = BTreeMap::new();
            e.insert("v".to_string(), serde_json::Value::from("x".to_string()));
            let err =
                exec.object_put("absent/1", &anon, e, Some(crate::Preconditions::if_match_value("*"))).unwrap_err();
            assert!(matches!(err, InvokeError::PreconditionFailed(_)), "* on absent → 412");
        }
        crate::tests::test_support::run_cases!(
            rollback_wasm_target_of_a_source_backed_verb_clears_source_media_type,
            read_object_tagged_on_a_blob_object_matches_the_get_tag_and_satisfies_if_match,
            object_put_if_match_atomic_matches_and_refuses_stale,
        );
    }

    #[test]
    fn set_at_if_cas_cases() {
        /// `set-at-if` is a per-property compare-and-swap: matching `expected` commits,
        /// a mismatch is `PreconditionFailed`, and `expected=None` is create-if-absent.
        fn set_at_if_cas_semantics() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            let anon = Principal::anonymous();

            // Create-if-absent: expected=None writes only when the property is absent.
            exec.ctx
                .object_set_at_if("list/1", "items", "[\"a\"]".into(), None, &anon, 0)
                .expect("create-if-absent commits on an absent property");
            // A second create-if-absent now conflicts (the property exists).
            let err = exec.ctx.object_set_at_if("list/1", "items", "[\"z\"]".into(), None, &anon, 0).unwrap_err();
            assert!(
                matches!(err, InvokeError::PreconditionFailed(_)),
                "expected=None on a present property → 412, got {err:?}"
            );

            // Matching expected commits the swap.
            exec.ctx
                .object_set_at_if("list/1", "items", "[\"a\",\"b\"]".into(), Some("[\"a\"]".into()), &anon, 0)
                .expect("matching expected commits");
            assert_eq!(
                exec.ctx.object_get_at("list/1", "items", &anon).as_ref().and_then(|v| v.as_str()),
                Some("[\"a\",\"b\"]")
            );

            // A stale expected is refused and leaves the value untouched.
            let err = exec
                .ctx
                .object_set_at_if("list/1", "items", "[\"a\",\"b\",\"c\"]".into(), Some("[\"a\"]".into()), &anon, 0)
                .unwrap_err();
            assert!(matches!(err, InvokeError::PreconditionFailed(_)), "stale CAS → 412");
            assert_eq!(
                exec.ctx.object_get_at("list/1", "items", &anon).as_ref().and_then(|v| v.as_str()),
                Some("[\"a\",\"b\"]"),
                "the refused CAS left the value untouched"
            );

            // Reserved names are rejected exactly as `set-at`.
            let err = exec.ctx.object_set_at_if("list/1", "$policy", "{}".into(), None, &anon, 0).unwrap_err();
            assert!(matches!(err, InvokeError::Forbidden(_)), "reserved name rejected");
        }
        /// #748: `set-at` and `set-at-if` refuse a property named in either reserved
        /// namespace (`@` as well as `$`) with `forbidden`, and store nothing.
        fn set_at_and_set_at_if_refuse_reserved_property_names() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
            let anon = Principal::anonymous();
            for name in ["$x", "@x"] {
                let err = exec.ctx.object_set_at("res/1", name, "v".into(), &anon, 0).unwrap_err();
                assert!(matches!(err, InvokeError::Forbidden(_)), "set-at {name}: {err:?}");
                let err = exec.ctx.object_set_at_if("res/1", name, "v".into(), None, &anon, 0).unwrap_err();
                assert!(matches!(err, InvokeError::Forbidden(_)), "set-at-if {name}: {err:?}");
                // Create-if-absent is the path most likely to slip past: an expected
                // value must not turn the refusal into a conflict either.
                let err =
                    exec.ctx.object_set_at_if("res/1", name, "v".into(), Some("old".into()), &anon, 0).unwrap_err();
                assert!(matches!(err, InvokeError::Forbidden(_)), "set-at-if(expected) {name}: {err:?}");
                assert!(
                    !store.get_attrs("res/1").unwrap_or_default().contains_key(name),
                    "{name} must not be stored by a refused write"
                );
            }
            // The refusals created no object; a plain name is unaffected.
            assert!(
                store.get_attrs("res/1").unwrap_or_default().is_empty(),
                "refused writes must not create the object"
            );
            exec.ctx.object_set_at("res/1", "ok", "v".into(), &anon, 0).expect("an ordinary name still writes");
            let attrs = store.get_attrs("res/1").unwrap();
            assert!(!attrs.contains_key("@x") && !attrs.contains_key("$x"), "{attrs:?}");
        }
        /// #748: the verb-bound `set` (checked through the buffered write gate) refuses
        /// `@x` exactly as it refuses `$x`.
        fn bound_set_refuses_reserved_property_names() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            let anon = Principal::anonymous();
            let empty = BTreeMap::new();
            for name in ["$x", "@x"] {
                let r = exec.ctx.buffered_prop_write_check("res/2", &empty, &empty, "res/2", &anon, name, true);
                assert!(matches!(r, Err(Deny::Forbidden(_))), "bound set {name} must be Forbidden");
            }
            assert!(
                exec.ctx.buffered_prop_write_check("res/2", &empty, &empty, "res/2", &anon, "ok", true).is_ok(),
                "an ordinary name passes the gate"
            );
        }
        crate::tests::test_support::run_cases!(
            set_at_if_cas_semantics,
            set_at_and_set_at_if_refuse_reserved_property_names,
            bound_set_refuses_reserved_property_names,
        );
    }

    // ---- ADR-0071: the verb-tier `object.query` binding -------------------------

    /// Seed `n` rows under `prefix` as `<prefix><i:04>` with a `slot` property
    /// cycling over `groups` — a stand-in for a table's rows with a select column.
    fn seed_rows(exec: &WasmtimeExecutor, prefix: &str, n: usize, groups: &[&str]) {
        for i in 0..n {
            let mut attrs = BTreeMap::new();
            attrs.insert("$owner".to_string(), serde_json::Value::from("anonymous".to_string()));
            attrs.insert("slot".to_string(), serde_json::Value::from(groups[i % groups.len()].to_string()));
            attrs.insert("ord".to_string(), serde_json::Value::from(format!("{i:04}")));
            exec.ctx.store.put_attrs(&format!("{prefix}{i:04}"), &attrs).expect("seed row");
        }
    }

    #[test]
    fn set_at_if_retry_cases() {
        /// Acceptance criterion #1 (verb-tier CAS leg): many threads each append a
        /// distinct element to ONE JSON-array property via the bounded read-modify-write
        /// retry loop `set-at-if` is built for — zero lost updates. The atomic
        /// compare-and-swap under the object write lock is what makes this hold; an
        /// unlocked read→write span would drop peers' appends.
        fn set_at_if_retry_loop_has_no_lost_updates_under_contention() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = Arc::new(WasmtimeExecutor::new(store).expect("executor"));
            let anon = Principal::anonymous();
            // Seed the collection property as an empty JSON array.
            exec.ctx.object_set_at_if("coll/1", "ids", "[]".into(), None, &anon, 0).expect("seed empty list");

            const WRITERS: usize = 8;
            const PER_WRITER: usize = 25;
            let mut handles = Vec::new();
            for w in 0..WRITERS {
                let exec = Arc::clone(&exec);
                handles.push(std::thread::spawn(move || {
                    let who = Principal::anonymous();
                    for i in 0..PER_WRITER {
                        let id = format!("{w}-{i}");
                        // Bounded retry: re-read committed, splice, CAS; loop on 412.
                        loop {
                            let prev = exec.ctx.object_get_at("coll/1", "ids", &who);
                            let mut list: Vec<String> =
                                serde_json::from_str(prev.as_ref().and_then(|v| v.as_str()).unwrap_or("[]")).unwrap();
                            list.push(id.clone());
                            let next = serde_json::to_string(&list).unwrap();
                            match exec.ctx.object_set_at_if("coll/1", "ids", next.into(), prev.clone(), &who, 0) {
                                Ok(_) => break,
                                Err(InvokeError::PreconditionFailed(_)) => continue,
                                Err(e) => panic!("unexpected error: {e:?}"),
                            }
                        }
                    }
                }));
            }
            for h in handles {
                h.join().expect("writer thread");
            }
            let final_list: Vec<String> = serde_json::from_str(
                exec.ctx.object_get_at("coll/1", "ids", &anon).as_ref().and_then(|v| v.as_str()).unwrap(),
            )
            .unwrap();
            assert_eq!(
                final_list.len(),
                WRITERS * PER_WRITER,
                "every append landed — no lost updates under the CAS retry loop"
            );
            // Every unique id is present exactly once.
            let uniq: std::collections::HashSet<&String> = final_list.iter().collect();
            assert_eq!(uniq.len(), WRITERS * PER_WRITER, "no duplicates, no drops");
        }
        /// ADR-0136 D4/D7: typed rows seeded through the store order by type rank then value, page
        /// across the rank boundary through SEALED tokens both ways, filter by canonical equality over
        /// the READABLE view, and cross the string-typed boundary as canonical text.
        fn typed_rows_order_page_filter_and_read_as_canonical_text() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            let anon = Principal::anonymous();
            let rows: [(&str, serde_json::Value); 7] = [
                ("s", serde_json::json!("a")),
                ("n2", serde_json::json!(2)),
                ("n3", serde_json::json!(3)),
                ("n10", serde_json::json!(10)),
                ("b", serde_json::json!(true)),
                ("arr", serde_json::json!([1])),
                ("obj", serde_json::json!({"a": 1})),
            ];
            for (name, v) in &rows {
                let attrs = BTreeMap::from([
                    ("$owner".to_string(), serde_json::json!("anonymous")),
                    ("v".to_string(), v.clone()),
                ]);
                exec.ctx.store.put_attrs(&format!("tv/{name}"), &attrs).expect("seed");
            }
            let asc = ["tv/s", "tv/n2", "tv/n3", "tv/n10", "tv/b", "tv/arr", "tv/obj"];
            for (descending, want) in [(false, asc.to_vec()), (true, asc.iter().rev().copied().collect())] {
                let (mut got, mut tok) = (Vec::new(), None::<String>);
                loop {
                    let (page, next) =
                        exec.query_objects("tv/", Some("v"), descending, None, 2, tok.as_deref(), &anon).expect("page");
                    assert!(page.len() <= 2);
                    got.extend(page.into_iter().map(|r| r.path));
                    match next {
                        Some(t) => tok = Some(t),
                        None => break,
                    }
                }
                assert_eq!(got, want, "descending={descending}");
            }
            // Equality over the readable view: the number 3 matches the literal `3` and nothing else.
            let (page, _) = exec.query_objects("tv/", None, false, Some(("v", "3")), 10, None, &anon).expect("filter");
            assert_eq!(page.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(), ["tv/n3"]);
            // The typed boundary (ADR-0136 D1): a typed value reads typed, a string reads as a string.
            assert_eq!(exec.ctx.object_get_at("tv/arr", "v", &anon), Some(serde_json::json!([1])));
            assert_eq!(exec.ctx.object_get_at("tv/n10", "v", &anon), Some(serde_json::json!(10)));
            assert_eq!(exec.ctx.object_get_at("tv/s", "v", &anon), Some(serde_json::json!("a")));
            let (page, _) = exec.query_objects("tv/", None, false, None, 10, None, &anon).expect("all");
            let obj = page.iter().find(|r| r.path == "tv/obj").expect("the object row");
            assert_eq!(crate::store::value_text(&obj.readable["v"]), r#"{"a":1}"#);
        }
        /// The binding is CHUNK-CAPABLE BY CONSTRUCTION: the host clamps every call to
        /// `MAX_VERB_QUERY_LIMIT` and treats `limit = 0` as the cap rather than as the
        /// store's "unbounded". A guest can therefore never materialize an unbounded
        /// result set inside its (24 MiB) script heap in one crossing — the design rule
        /// ADR-0071 exists to hold.
        fn verb_query_clamps_the_per_call_limit() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            let anon = Principal::anonymous();
            let n = MAX_VERB_QUERY_LIMIT + 200;
            seed_rows(&exec, "rows/", n, &["A"]);

            // `0` is NOT "unbounded" at the verb tier — it means the cap.
            let (page, cursor) =
                exec.ctx.verb_query("rows/", None, false, None, 0, None, &anon, None, 64 << 20).expect("first page");
            assert_eq!(page.len(), MAX_VERB_QUERY_LIMIT, "limit=0 yields the cap, not all {n} rows");
            assert!(cursor.is_some(), "more rows remain, so a continuation cursor is returned");

            // An over-large limit clamps to the cap (silently, with a cursor — pagination
            // still progresses rather than the call failing).
            let (page, cursor) = exec
                .ctx
                .verb_query("rows/", None, false, None, 100_000, None, &anon, None, 64 << 20)
                .expect("first page");
            assert_eq!(page.len(), MAX_VERB_QUERY_LIMIT, "an over-large limit clamps to the cap");
            assert!(cursor.is_some());

            // A modest limit is honored exactly.
            let (page, _) =
                exec.ctx.verb_query("rows/", None, false, None, 7, None, &anon, None, 64 << 20).expect("first page");
            assert_eq!(page.len(), 7, "a within-cap limit is honored exactly");
        }
        crate::tests::test_support::run_cases!(
            set_at_if_retry_loop_has_no_lost_updates_under_contention,
            typed_rows_order_page_filter_and_read_as_canonical_text,
            verb_query_clamps_the_per_call_limit,
        );
    }

    #[test]
    fn verb_query_acl_filters_cases() {
        /// ACL parity: the binding filters by exactly the gate `get-at` applies, against
        /// the runs-as-caller — so a non-owner's query over a `$policy.read:["owner"]`
        /// tree sees only what it could have read one `get-at` at a time. The query is an
        /// accelerator, never a widening of authority.
        fn verb_query_acl_filters_for_a_non_owner_caller() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            put_protected(&exec, "vault/1", "alice", r#"{"read":["owner"]}"#, &[("body", "s1")]);
            put_protected(&exec, "vault/2", "alice", r#"{"read":["owner"]}"#, &[("body", "s2")]);
            put_protected(&exec, "vault/3", "alice", r#"{"read":["public"]}"#, &[("body", "open")]);

            let (mine, _) = exec
                .ctx
                .verb_query("vault/", None, false, None, 50, None, &alice(), None, 64 << 20)
                .expect("first page");
            assert_eq!(mine.len(), 3, "the owner sees the whole tree");

            let (theirs, _) =
                exec.ctx.verb_query("vault/", None, false, None, 50, None, &bob(), None, 64 << 20).expect("first page");
            let paths: Vec<&str> = theirs.iter().map(|o| o.path.as_str()).collect();
            assert_eq!(paths, vec!["vault/3"], "a non-owner sees only the public object");
            assert_eq!(theirs[0].readable.str_of("body"), Some("open"), "and only its readable properties");
            // Cross-check the accelerator against the one-at-a-time path it replaces.
            assert_eq!(exec.ctx.object_get_at("vault/1", "body", &bob()), None);

            // A predicate on a value the caller may not read is no information-leak
            // oracle: it matches nothing rather than confirming the hidden value.
            let (probe, _) = exec
                .ctx
                .verb_query("vault/", None, false, Some(("body", "s1")), 50, None, &bob(), None, 64 << 20)
                .expect("first page");
            assert!(probe.is_empty(), "a denied property never matches the predicate");
            let (owner_probe, _) = exec
                .ctx
                .verb_query("vault/", None, false, Some(("body", "s1")), 50, None, &alice(), None, 64 << 20)
                .expect("first page");
            assert_eq!(owner_probe.len(), 1, "the owner's identical predicate does match");
        }
        /// Pushdown + keyset pagination through the binding: an equality predicate plus
        /// an ordering, walked in small pages by threading the returned cursor, visits
        /// every survivor exactly once, in order, and ends with `cursor = none`.
        fn verb_query_predicate_and_cursor_paginate() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            let anon = Principal::anonymous();
            seed_rows(&exec, "t/rows/", 12, &["A", "B", "C"]);

            let mut seen: Vec<String> = Vec::new();
            let mut token: Option<String> = None;
            for _ in 0..10 {
                let (page, next) = exec
                    .ctx
                    .verb_query(
                        "t/rows/",
                        Some("ord"),
                        false,
                        Some(("slot", "A")),
                        2,
                        token.as_deref(),
                        &anon,
                        None,
                        64 << 20,
                    )
                    .expect("a token this executor issued is accepted");
                seen.extend(page.iter().map(|o| o.path.clone()));
                token = next;
                if token.is_none() {
                    break;
                }
            }
            assert!(token.is_none(), "pagination terminates with an exhausted cursor");
            assert_eq!(
                seen,
                vec!["t/rows/0000", "t/rows/0003", "t/rows/0006", "t/rows/0009"],
                "every predicate survivor, in `ord` order, exactly once"
            );

            // Descending reverses the same survivor set.
            let (desc, _) = exec
                .ctx
                .verb_query("t/rows/", Some("ord"), true, Some(("slot", "A")), 50, None, &anon, None, 64 << 20)
                .expect("first page");
            let desc_paths: Vec<&str> = desc.iter().map(|o| o.path.as_str()).collect();
            assert_eq!(desc_paths, vec!["t/rows/0009", "t/rows/0006", "t/rows/0003", "t/rows/0000"]);

            // Each row carries the readable map (one crossing instead of N `get-at`s)
            // plus the raw value it was ordered on.
            assert_eq!(desc[0].readable.str_of("slot"), Some("A"));
            assert_eq!(desc[0].order_value, "0009");
        }
        /// ADR-0077 item 4: the ACL-filtering loop above the store
        /// (`ExecCtx::query_objects_capped`) reads `store.page_keys` in batches,
        /// threading the store's own returned cursor forward between them — the ADR
        /// states this "falls out of the store fix and needs no interface change," but
        /// says to verify it with a test rather than assume it. This seeds enough rows
        /// that the ACL loop needs several batches per page (`batch = max(2*(limit+1),
        /// 64)`), then confirms the SECOND caller-visible page doesn't re-read attrs
        /// for the rows the FIRST page already visited — i.e. the resumed cost is
        /// O(window), not O(collection), one level up from the raw `Store::query` fix.
        fn query_objects_capped_resume_does_not_reread_attrs_before_the_cursor() {
            let concrete = Arc::new(MemStore::new());
            let store: Arc<dyn VerbStore> = concrete.clone();
            let exec = WasmtimeExecutor::new(store).expect("executor");
            let anon = Principal::anonymous();
            // Comfortably more than one ACL-loop batch (batch >= 64) per page.
            seed_rows(&exec, "many/", 500, &["A"]);

            let before_page1 = concrete.read_calls();
            let (page1, cursor) = exec
                .ctx
                .query_objects_capped(TokenPlane::Listing, "many/", None, false, None, 10, None, &anon, 10_000)
                .expect("first page");
            let page1_reads = concrete.read_calls() - before_page1;
            assert_eq!(page1.len(), 10);
            assert!(page1_reads < 500, "page 1 already read {page1_reads} attrs out of 500 rows");

            let before_page2 = concrete.read_calls();
            let (page2, _) = exec
                .ctx
                .query_objects_capped(
                    TokenPlane::Listing,
                    "many/",
                    None,
                    false,
                    None,
                    10,
                    cursor.as_deref(),
                    &anon,
                    10_000,
                )
                .expect("page 1's own token is accepted");
            let page2_reads = concrete.read_calls() - before_page2;
            assert_eq!(page2.len(), 10);
            assert_eq!(page2[0].path, "many/0010", "page 2 resumes right after page 1's last row");
            // The page loop reads keys, and loads their records, ONE batch at a time
            // (`max(2*(limit+1), 64)` == 64 here) regardless of this ADR — that alone
            // (not a re-scan) accounts for page 2 reading somewhat more than its 10-row
            // page. The regression this test exists to catch is a re-scan FROM THE
            // PREFIX'S START on every batch, which would cost close to the full
            // 500-row collection; a resumed store cursor keeps it near one batch.
            assert!(
                page2_reads <= 80,
                "page 2 (resumed) read attrs {page2_reads} times — expected O(window) \
                 (~1 batch, <= 80), not O(collection) (500 rows); the ACL loop is re-scanning"
            );
        }
        crate::tests::test_support::run_cases!(
            verb_query_acl_filters_for_a_non_owner_caller,
            verb_query_predicate_and_cursor_paginate,
            query_objects_capped_resume_does_not_reread_attrs_before_the_cursor,
        );
    }

    // ---- property-ordered pages over a broad prefix with sparse readable rows ----

    const SPARSE_ROWS: usize = 2_000;
    /// The ACL loop's per-call store batch for the limits these tests use: `max(2*(limit+1), 64)`.
    const SPARSE_BATCH: usize = 64;

    /// `SPARSE_ROWS` rows under `sp/` ordered by the undeclared public property `k` (distinct values, not
    /// in path order). Every 100th row is `hit`. With `acl_sparse` only the hit rows are readable to bob
    /// (the rest carry an owner-only `$policy`); otherwise every row is readable and the sparseness comes
    /// from a predicate. Returns the hit rows' paths in ascending `k` order.
    fn seed_sparse(exec: &WasmtimeExecutor, acl_sparse: bool) -> Vec<String> {
        let open = policy_json(false, &["public"], &["owner"], &["owner"]);
        let closed = policy_json(false, &["owner"], &["owner"], &["owner"]);
        let mut hits: Vec<(String, String)> = Vec::new();
        for i in 0..SPARSE_ROWS {
            let k = format!("{:04}", (i * 7) % SPARSE_ROWS);
            let path = format!("sp/{i:04}");
            let hit = i % 100 == 0;
            let policy = if acl_sparse && !hit { &closed } else { &open };
            seed(exec, &path, "alice", &[("k", &k), ("slot", if hit { "hit" } else { "miss" }), ("$policy", policy)]);
            if hit {
                hits.push((k, path));
            }
        }
        hits.sort();
        hits.into_iter().map(|(_, p)| p).collect()
    }

    /// Walk every page of one ordered query, asserting each page's counted store reads stay within one pass
    /// over the prefix plus two ACL batches. The ACL loop re-asks the store per batch, so a store that
    /// re-scans and re-sorts the whole prefix on every batch spends many passes on one short page.
    fn walk_sparse_pages(
        label: &str,
        exec: &WasmtimeExecutor,
        reads: &dyn Fn() -> usize,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: usize,
        expect: &[String],
    ) {
        let who = bob();
        // The keys cost one pass, and each examined row is read again by its path (ADR-0071).
        let bound = 2 * SPARSE_ROWS + SPARSE_BATCH;
        let mut seen: Vec<String> = Vec::new();
        let mut token: Option<String> = None;
        let mut pages = 0;
        loop {
            let before = reads();
            let (page, next) = exec
                .ctx
                .query_objects_capped(
                    TokenPlane::Listing,
                    "sp/",
                    Some("k"),
                    descending,
                    predicate,
                    limit,
                    token.as_deref(),
                    &who,
                    10_000,
                )
                .expect("page");
            let spent = reads() - before;
            assert!(
                spent <= bound,
                "{label}: page {pages} (desc={descending}, limit={limit}) cost {spent} store reads; the bound is \
                 one pass over the {SPARSE_ROWS}-row prefix, one read per examined row and one {SPARSE_BATCH}-row batch \
                 ({bound})"
            );
            seen.extend(page.iter().map(|o| o.path.clone()));
            pages += 1;
            assert!(pages <= 50, "{label}: pagination does not terminate");
            match next {
                Some(t) => {
                    assert_eq!(
                        page.len(),
                        limit,
                        "{label}: a token comes with a full page when no scan cap is in play"
                    );
                    assert!(seen.len() < expect.len(), "{label}: a token was issued with no readable row left");
                    token = Some(t);
                }
                None => break,
            }
        }
        assert_eq!(seen, expect, "{label}: the pages concatenate to the full ordered readable result");
    }

    type SparseCase = (&'static str, Arc<dyn VerbStore>, Box<dyn Fn() -> usize>);

    fn sparse_workload(acl_sparse: bool) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mem = Arc::new(MemStore::new());
        let fs = Arc::new(crate::store::FsStore::open(dir.path()).expect("FsStore"));
        let cases: Vec<SparseCase> = vec![
            (
                "mem",
                mem.clone(),
                Box::new({
                    let m = mem.clone();
                    move || m.read_calls()
                }),
            ),
            (
                "fs",
                fs.clone(),
                Box::new({
                    let f = fs.clone();
                    move || f.read_calls()
                }),
            ),
        ];
        for (name, store, reads) in cases {
            let exec = exec_on(store);
            let asc = seed_sparse(&exec, acl_sparse);
            let desc: Vec<String> = asc.iter().rev().cloned().collect();
            let pred = if acl_sparse { None } else { Some(("slot", "hit")) };
            let label = format!("{name} acl_sparse={acl_sparse}");
            for limit in [10, 3] {
                walk_sparse_pages(&label, &exec, &*reads, false, pred, limit, &asc);
                walk_sparse_pages(&label, &exec, &*reads, true, pred, limit, &desc);
            }
        }
    }

    #[test]
    fn property_ordered_cases() {
        /// A page over rows the caller mostly cannot read costs one prefix pass, not one per ACL batch.
        fn property_ordered_page_with_sparse_readable_rows_costs_one_prefix_pass() {
            sparse_workload(true);
        }
        /// With the scan cap at 150, every page of a `k`-ordered query ends at the 150th examined row: its
        /// readable rows are the hits whose `k` falls in that window, and a token follows while rows remain.
        fn property_ordered_scan_cap_pages_end_at_the_last_examined_row() {
            let dir = tempfile::tempdir().expect("tempdir");
            let stores: Vec<(&str, Arc<dyn VerbStore>)> = vec![
                ("mem", Arc::new(MemStore::new())),
                ("fs", Arc::new(crate::store::FsStore::open(dir.path()).expect("FsStore"))),
            ];
            const CAP: usize = 150;
            for (name, store) in stores {
                let exec = exec_on(store);
                seed_sparse(&exec, true);
                // k = (i*7)%2000 permutes 0..2000, so a row's rank in k order is its k.
                let hits: Vec<(usize, String)> =
                    (0..SPARSE_ROWS).step_by(100).map(|i| ((i * 7) % SPARSE_ROWS, format!("sp/{i:04}"))).collect();
                for descending in [false, true] {
                    let mut token: Option<String> = None;
                    let mut pages = 0usize;
                    loop {
                        let (page, next) = exec
                            .ctx
                            .query_objects_capped(
                                TokenPlane::Listing,
                                "sp/",
                                Some("k"),
                                descending,
                                None,
                                10,
                                token.as_deref(),
                                &bob(),
                                CAP,
                            )
                            .expect("page");
                        let (lo, hi) = if descending {
                            (SPARSE_ROWS.saturating_sub(CAP * (pages + 1)), SPARSE_ROWS - CAP * pages)
                        } else {
                            (CAP * pages, (CAP * (pages + 1)).min(SPARSE_ROWS))
                        };
                        let mut want: Vec<&(usize, String)> =
                            hits.iter().filter(|(k, _)| *k >= lo && *k < hi).collect();
                        want.sort();
                        if descending {
                            want.reverse();
                        }
                        let want: Vec<String> = want.into_iter().map(|(_, p)| p.clone()).collect();
                        let got: Vec<String> = page.iter().map(|o| o.path.clone()).collect();
                        assert_eq!(got, want, "{name} desc={descending} page {pages} covers k in [{lo},{hi})");
                        let rows_remain = if descending { lo > 0 } else { hi < SPARSE_ROWS };
                        assert_eq!(
                            next.is_some(),
                            rows_remain,
                            "{name} desc={descending} page {pages}: a token while rows remain past the cap"
                        );
                        pages += 1;
                        match next {
                            Some(t) => token = Some(t),
                            None => break,
                        }
                    }
                    assert_eq!(
                        pages,
                        SPARSE_ROWS.div_ceil(CAP),
                        "{name} desc={descending}: one page per {CAP} examined rows"
                    );
                }
            }
        }
        /// Rows under one owner-only anchor, read by a caller who may not read them, with an ancestor-read cap
        /// of 3: the 64-row ACL loop re-reads the two ancestors in its second batch and ends the page at the cap
        /// with a token. A property-ordered page, which asks the store once, ends at the same row.
        fn property_ordered_ancestor_read_cap_ends_the_page_where_path_order_does() {
            let dir = tempfile::tempdir().expect("tempdir");
            let stores: Vec<(&str, Arc<dyn VerbStore>)> = vec![
                ("mem", Arc::new(MemStore::new())),
                ("fs", Arc::new(crate::store::FsStore::open(dir.path()).expect("FsStore"))),
            ];
            for (name, store) in stores {
                let exec = exec_on(store);
                seed(&exec, "t", "alice", &[("$policy", &policy_json(true, &["owner"], &["owner"], &["owner"]))]);
                for i in 0..100 {
                    let k = format!("{:03}", (i * 37) % 100);
                    seed(&exec, &format!("t/s/r{i:03}"), "alice", &[("k", &k)]);
                }
                for order in [None, Some("k")] {
                    // 100 rows: a page ends at the 65th (the second batch's first row spends the 3rd read), the
                    // next holds the last 35 and has no token. A memo cleared at any other interval changes the count.
                    let mut token: Option<String> = None;
                    let mut pages = 0usize;
                    loop {
                        let (page, next) = exec
                            .ctx
                            .query_objects_until(
                                TokenPlane::Query,
                                "t/s/",
                                order,
                                false,
                                None,
                                10,
                                token.as_deref(),
                                &bob(),
                                10_000,
                                3,
                                None,
                            )
                            .expect("page");
                        assert!(page.is_empty(), "{name} order={order:?}: the anchor denies bob");
                        pages += 1;
                        assert!(pages <= 10, "{name} order={order:?}: pagination does not terminate");
                        match next {
                            Some(t) => token = Some(t),
                            None => break,
                        }
                    }
                    assert_eq!(
                        pages, 2,
                        "{name} order={order:?}: the ancestor-read cap ends one page, the rest fits the next"
                    );
                }
            }
        }
        crate::tests::test_support::run_cases!(
            property_ordered_page_with_sparse_readable_rows_costs_one_prefix_pass,
            property_ordered_scan_cap_pages_end_at_the_last_examined_row,
            property_ordered_ancestor_read_cap_ends_the_page_where_path_order_does,
        );
    }

    // ---- request-scoped ancestor reads: one raw read per ancestor per listing ----

    /// `prefix` + `depth` filler segments + `leaf`; the filler is shared by every row of one prefix.
    fn deep_path(prefix: &str, depth: usize, leaf: &str) -> String {
        format!("{prefix}{}{leaf}", "s/".repeat(depth))
    }

    /// Declare `n` unset-by-default `inherit` properties on `prefix` (one verb each).
    fn declare_inherit_props(exec: &WasmtimeExecutor, prefix: &str, n: usize) {
        for i in 0..n {
            let mut pd = acl_pdef(&format!("p{i}"), PropScope::Instance, Subject::Public, Subject::Public);
            pd.inherit = true;
            exec.ctx.registry.insert(prefix, &format!("decl{i}"), verb_owned_by("alice", pd));
        }
    }

    fn list_all(
        exec: &WasmtimeExecutor,
        prefix: &str,
        predicate: Option<(&str, &str)>,
        who: &Principal,
        bound_scan: usize,
    ) -> (Vec<crate::store::QueryObject>, Option<String>) {
        exec.ctx
            .query_objects_capped(TokenPlane::Listing, prefix, None, false, predicate, 1000, None, who, bound_scan)
            .expect("listing")
    }

    #[test]
    fn property_ordered_page_cases() {
        /// The same bound when a predicate, not the ACL, makes the page sparse.
        fn property_ordered_page_with_a_selective_predicate_costs_one_prefix_pass() {
            sparse_workload(false);
        }
        /// Rows that share every ancestor under one denying anchor: the governing-policy walk reads each
        /// shared ancestor once per listing, not once per row.
        fn listing_under_a_denying_anchor_reads_each_shared_ancestor_once() {
            const N: usize = 50;
            const D: usize = 40;
            let mem = Arc::new(MemStore::new());
            let store: Arc<dyn VerbStore> = mem.clone();
            let mut exec = WasmtimeExecutor::new(store).expect("executor");
            exec.set_policy_inheritance(true);
            seed(&exec, "ws", "alice", &[("$policy", &policy_json(true, &["owner"], &["owner"], &["owner"]))]);
            for i in 0..N {
                seed(&exec, &deep_path("ws/", D, &format!("r{i:03}")), "alice", &[("body", "x")]);
            }
            let before = mem.read_calls();
            let (rows, _) = list_all(&exec, "ws/", None, &bob(), 10_000);
            let reads = mem.read_calls() - before;
            assert!(rows.is_empty(), "the anchor denies bob every row");
            assert!(
                reads <= N + D + 20,
                "{reads} store reads for {N} rows at depth {D}; shared ancestors must be read once"
            );
        }
        /// Value inheritance with policy inheritance off: P unset inherit properties cost one ancestor
        /// walk, not P.
        fn single_read_walks_ancestors_once_however_many_inherit_properties_are_unset() {
            const D: usize = 40;
            const P: usize = 8;
            let mem = Arc::new(MemStore::new());
            let store: Arc<dyn VerbStore> = mem.clone();
            let exec = WasmtimeExecutor::new(store).expect("executor");
            declare_inherit_props(&exec, "t/", P);
            let path = deep_path("t/", D, "leaf");
            seed(&exec, &path, "anonymous", &[("body", "x")]);
            let before = mem.read_calls();
            let got = exec.ctx.read_object_checked(&path, &bob()).expect("no fault").expect("readable");
            let reads = mem.read_calls() - before;
            assert_eq!(got.get("body").and_then(|v| v.as_str()), Some("x"));
            assert!(
                reads <= D + 10,
                "{reads} store reads for one object at depth {D} with {P} unset inherit properties"
            );
        }
        crate::tests::test_support::run_cases!(
            property_ordered_page_with_a_selective_predicate_costs_one_prefix_pass,
            listing_under_a_denying_anchor_reads_each_shared_ancestor_once,
            single_read_walks_ancestors_once_however_many_inherit_properties_are_unset,
        );
    }

    #[test]
    fn listing_with_unset_inherit_cases() {
        fn listing_with_unset_inherit_properties_reads_each_shared_ancestor_once() {
            const N: usize = 50;
            const D: usize = 40;
            const P: usize = 8;
            let mem = Arc::new(MemStore::new());
            let store: Arc<dyn VerbStore> = mem.clone();
            let exec = WasmtimeExecutor::new(store).expect("executor");
            declare_inherit_props(&exec, "t/", P);
            for i in 0..N {
                seed(&exec, &deep_path("t/", D, &format!("r{i:03}")), "anonymous", &[("body", "x")]);
            }
            let before = mem.read_calls();
            let (rows, _) = list_all(&exec, "t/", Some(("body", "never")), &bob(), 10_000);
            let reads = mem.read_calls() - before;
            assert!(rows.is_empty(), "the predicate matches nothing");
            assert!(
                reads <= 2 * N + D + 20,
                "{reads} store reads for {N} rows at depth {D} with {P} unset inherit properties"
            );
        }
        /// Rows with disjoint deep ancestries share no memo entry, so the per-listing read bound is what
        /// ends the page: a short page with a token, and the pages together are the unbounded listing.
        fn listing_with_disjoint_deep_ancestries_ends_the_page_at_the_read_bound() {
            const N: usize = 80;
            const D: usize = 450;
            let mem = Arc::new(MemStore::new());
            let store: Arc<dyn VerbStore> = mem.clone();
            let exec = WasmtimeExecutor::new(store).expect("executor");
            declare_inherit_props(&exec, "t/", 1);
            let mut want: Vec<String> = Vec::new();
            for i in 0..N {
                let p = deep_path(&format!("t/d{i:03}/"), D, "leaf");
                assert!(p.len() <= 1024, "fixture path within the path cap");
                seed(&exec, &p, "anonymous", &[("body", "x")]);
                want.push(p);
            }
            want.sort();

            let mut seen: Vec<String> = Vec::new();
            let mut token: Option<String> = None;
            let mut pages = 0usize;
            loop {
                let before = mem.read_calls();
                let (page, next) = exec
                    .ctx
                    .query_objects_capped(
                        TokenPlane::Listing,
                        "t/",
                        None,
                        false,
                        None,
                        1000,
                        token.as_deref(),
                        &bob(),
                        10_000,
                    )
                    .expect("page");
                let reads = mem.read_calls() - before;
                pages += 1;
                if pages == 1 {
                    assert!(
                        next.is_some(),
                        "the first page must end at the read bound with a token ({} rows, {reads} reads)",
                        page.len()
                    );
                    assert!(page.len() < N, "the first page is short, got {}", page.len());
                }
                assert!(!page.is_empty() || next.is_none(), "every page examines at least one row");
                seen.extend(page.iter().map(|o| o.path.clone()));
                token = next;
                if token.is_none() || pages > 200 {
                    break;
                }
            }
            assert!(token.is_none(), "pagination terminates");
            assert!(pages > 1, "the bound split the listing");
            assert_eq!(seen, want, "same rows, same order, no duplicates");
        }
        /// The memo shares raw reads only; the ACL verdict stays per row and per caller.
        fn listing_and_single_read_agree_on_inherited_values_and_denied_holders() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            let mut pd = acl_pdef("x", PropScope::Instance, Subject::Public, Subject::Public);
            pd.inherit = true;
            exec.ctx.registry.insert("a/", "decl", verb_owned_by("alice", pd.clone()));
            exec.ctx.registry.insert("g/", "decl", verb_owned_by("alice", pd));
            // `a` holds x but denies carol; `g` holds x and is public.
            put_protected(&exec, "a", "alice", r#"{"read":["owner"]}"#, &[("x", "ancestor-secret")]);
            put_protected(&exec, "g", "alice", r#"{"read":["public"]}"#, &[("x", "granted")]);
            for p in ["a/b", "a/c", "g/b", "g/c"] {
                put_protected(&exec, p, "bob", r#"{"read":["public"]}"#, &[("note", "n")]);
            }
            for (prefix, who, expect) in
                [("a/", carol(), None), ("a/", alice(), Some("ancestor-secret")), ("g/", carol(), Some("granted"))]
            {
                let (rows, _) = list_all(&exec, prefix, None, &who, 10_000);
                assert_eq!(rows.len(), 2, "{prefix} {:?}", who.subject);
                for r in &rows {
                    assert_eq!(r.readable.str_of("x"), expect, "listing {} as {:?}", r.path, who.subject);
                    let single = exec.ctx.read_object_checked(&r.path, &who).expect("no fault").expect("readable");
                    assert_eq!(
                        single.get("x").and_then(|v| v.as_str()),
                        expect,
                        "single read {} as {:?}",
                        r.path,
                        who.subject
                    );
                }
            }
        }
        crate::tests::test_support::run_cases!(
            listing_with_unset_inherit_properties_reads_each_shared_ancestor_once,
            listing_with_disjoint_deep_ancestries_ends_the_page_at_the_read_bound,
            listing_and_single_read_agree_on_inherited_values_and_denied_holders,
        );
    }

    /// Seeds anchor `ws/w1/secrets`, mount slot `ws/w1/secrets/k` (stores `p`) and child
    /// `ws/w1/secrets/k/c`, declaring each of `decls` inheritable in the order given. The child's
    /// own `$policy` keeps its object-level gate from walking ancestors.
    fn mount_slot_under_anchor(
        decls: &[&str],
    ) -> (WasmtimeExecutor, Arc<crate::tests::fault_store_tests::FaultStore>, crate::store::Attrs) {
        let mem = Arc::new(MemStore::new());
        let fs = crate::tests::fault_store_tests::FaultStore::new(mem);
        let store: Arc<dyn VerbStore> = fs.clone();
        let mut exec = WasmtimeExecutor::new(store).expect("executor");
        exec.set_policy_inheritance(true);
        exec.set_secrets_mount_pattern(Some("ws/{ws}/secrets/{name}".to_string()));
        for name in decls {
            let mut pd = acl_pdef(name, PropScope::Instance, Subject::Public, Subject::Public);
            pd.inherit = true;
            exec.ctx.registry.insert("ws/", &format!("decl-{name}"), verb_owned_by("alice", pd));
        }
        seed(&exec, "ws/w1/secrets", "alice", &[("$policy", &policy_json(true, &["public"], &["owner"], &["owner"]))]);
        seed(&exec, "ws/w1/secrets/k", "alice", &[("p", "slot-p")]);
        seed(
            &exec,
            "ws/w1/secrets/k/c",
            "alice",
            &[("$policy", &policy_json(false, &["public"], &["owner"], &["owner"]))],
        );
        let attrs = exec.ctx.store.get_attrs("ws/w1/secrets/k/c").expect("child attrs");
        (exec, fs, attrs)
    }

    #[test]
    fn ancestor_store_fault_still_cases() {
        /// A store fault on an ancestor never reads as "no holder": the single read is `Unavailable`
        /// and the listing omits the row.
        fn ancestor_store_fault_still_fails_closed_for_listing_and_single_read() {
            let mem = Arc::new(MemStore::new());
            let fs = crate::tests::fault_store_tests::FaultStore::new(mem);
            let store: Arc<dyn VerbStore> = fs.clone();
            let exec = WasmtimeExecutor::new(store).expect("executor");
            let mut pd = acl_pdef("x", PropScope::Instance, Subject::Public, Subject::Public);
            pd.inherit = true;
            exec.ctx.registry.insert("h/", "decl", verb_owned_by("alice", pd));
            put_protected(&exec, "h", "alice", r#"{"read":["public"]}"#, &[("x", "held")]);
            for p in ["h/r1", "h/r2"] {
                put_protected(&exec, p, "alice", r#"{"read":["public"]}"#, &[("note", "n")]);
            }
            let (rows, _) = list_all(&exec, "h/", None, &bob(), 10_000);
            assert_eq!(rows.len(), 2, "control: both rows list");
            assert_eq!(rows[0].readable.str_of("x"), Some("held"), "control: the held value is inherited");

            fs.fail_get_attrs("h");
            let (rows, _) = list_all(&exec, "h/", None, &bob(), 10_000);
            assert!(
                rows.is_empty(),
                "a faulted ancestor omits the rows: {:?}",
                rows.iter().map(|r| &r.path).collect::<Vec<_>>()
            );
            let single = exec.ctx.read_object_checked("h/r1", &bob());
            assert!(matches!(single, Err(InvokeError::Unavailable(_))), "single read is Unavailable, got {single:?}");
            assert!(fs.injected() > 0, "the injected ancestor fault was never exercised");
        }
        /// A policy narrowed between two store batches of one listing must govern a row fetched in the
        /// second batch: an ancestor record memoised while judging batch one predates that row.
        fn listing_does_not_judge_a_later_batch_row_by_an_ancestor_memoised_earlier() {
            let mem = Arc::new(MemStore::new());
            let fs = crate::tests::fault_store_tests::FaultStore::new(mem.clone());
            let store: Arc<dyn VerbStore> = fs.clone();
            let mut exec = WasmtimeExecutor::new(store).expect("executor");
            exec.set_policy_inheritance(true);
            seed(&exec, "ws", "alice", &[("$policy", &policy_json(true, &["public"], &["owner"], &["owner"]))]);
            // More than one store batch (batch = max(2*(limit+1), 64) = 64) of rows the filter skips.
            for i in 0..70 {
                seed(&exec, &format!("ws/r{i:03}"), "alice", &[("kind", "plain")]);
            }
            let hook_mem = mem.clone();
            let narrowed = policy_json(true, &["owner"], &["owner"], &["owner"]);
            fs.before_query_after(
                1,
                Box::new(move || {
                    let mut ws = BTreeMap::new();
                    ws.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
                    ws.insert("$policy".to_string(), serde_json::Value::from(narrowed));
                    hook_mem.put_attrs("ws", &ws).expect("narrow the anchor");
                    let mut zz = BTreeMap::new();
                    zz.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
                    zz.insert("kind".to_string(), serde_json::Value::from("secret".to_string()));
                    hook_mem.put_attrs("ws/zz", &zz).expect("write the secret row");
                }),
            );
            let (rows, _) = exec
                .ctx
                .query_objects_capped(
                    TokenPlane::Listing,
                    "ws/",
                    None,
                    false,
                    Some(("kind", "secret")),
                    1,
                    None,
                    &bob(),
                    10_000,
                )
                .expect("listing");
            assert!(
                mem.get_attrs("ws/zz").map(|a| a.contains_key("kind")).unwrap_or(false),
                "the hook never ran, so the cell proves nothing"
            );
            assert!(
                rows.iter().all(|r| r.path != "ws/zz"),
                "bob listed ws/zz under an anchor narrowed to owner-only: {:?}",
                rows.iter().map(|r| &r.path).collect::<Vec<_>>()
            );
        }
        /// The inherit walk reads every ancestor it passes, in the unmemoised order, even a mount slot
        /// whose `value` is never inherited: a later pass in the same read judges that slot by the
        /// anchor above it, so the anchor may not be fetched first.
        fn inherit_walk_reads_a_mount_slot_before_the_anchor_above_it() {
            let (exec, fs, attrs) = mount_slot_under_anchor(&["value", "p"]);
            let before = fs.get_attrs_log().len();
            exec.ctx.read_object_from_attrs_held("ws/w1/secrets/k/c", &attrs, &bob()).expect("no fault");
            let log = fs.get_attrs_log()[before..].to_vec();
            let at = |p: &str| log.iter().position(|x| x == p);
            let (slot, anchor) = (at("ws/w1/secrets/k"), at("ws/w1/secrets"));
            assert!(slot.is_some() && anchor.is_some(), "both ancestors must be read: {log:?}");
            assert!(slot < anchor, "the anchor was read before the mount slot: {log:?}");
        }
        crate::tests::test_support::run_cases!(
            ancestor_store_fault_still_fails_closed_for_listing_and_single_read,
            listing_does_not_judge_a_later_batch_row_by_an_ancestor_memoised_earlier,
            inherit_walk_reads_a_mount_slot_before_the_anchor_above_it,
        );
    }

    #[test]
    fn store_fault_cases() {
        /// A store fault on the mount slot fails the read closed, never as the anchor's value or a
        /// farther holder's. Only `value` is declared, so nothing else reads the slot.
        fn store_fault_on_a_mount_slot_fails_the_inherit_walk_closed() {
            let (exec, fs, attrs) = mount_slot_under_anchor(&["value"]);
            seed(
                &exec,
                "ws/w1/secrets",
                "alice",
                &[
                    ("$policy", &policy_json(true, &["public"], &["owner"], &["owner"])),
                    ("value", "anchor-value"),
                    ("p", "anchor-p"),
                ],
            );
            fs.fail_get_attrs("ws/w1/secrets/k");
            let got = exec.ctx.read_object_from_attrs_held("ws/w1/secrets/k/c", &attrs, &bob());
            assert!(
                matches!(got, Err(InvokeError::Unavailable(_))),
                "a faulted mount slot must be Unavailable, got {got:?}"
            );
            assert!(fs.injected() > 0, "the injected fault on the mount slot was never exercised");
        }
        /// Rows read under one memo scope: an anchor memoised for row one may not judge row two, whose
        /// holder is read fresh after the anchor was narrowed.
        fn a_later_row_is_not_judged_by_an_anchor_memoised_for_an_earlier_row() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let mut exec = WasmtimeExecutor::new(store).expect("executor");
            exec.set_policy_inheritance(true);
            let mut pd = acl_pdef("p", PropScope::Instance, Subject::Public, Subject::Public);
            pd.inherit = true;
            exec.ctx.registry.insert("ws/", "decl-p", verb_owned_by("alice", pd));
            seed(&exec, "ws/g", "alice", &[("$policy", &policy_json(true, &["public"], &["owner"], &["owner"]))]);
            seed(&exec, "ws/g/a", "alice", &[("note", "n")]);
            seed(&exec, "ws/g/k", "alice", &[("note", "n")]);
            seed(&exec, "ws/g/k/c", "alice", &[("note", "n")]);
            let attrs_of = |path: &str| exec.ctx.store.get_attrs(path).expect("attrs");
            let (a, c) = (attrs_of("ws/g/a"), attrs_of("ws/g/k/c"));

            let scope = AncestorMemoScope::open();
            let first = exec.ctx.read_object_from_attrs_held("ws/g/a", &a, &bob()).expect("no fault");
            assert!(first.is_some(), "control: row one is readable while the anchor is public");
            seed(&exec, "ws/g", "alice", &[("$policy", &policy_json(true, &["owner"], &["owner"], &["owner"]))]);
            seed(&exec, "ws/g/k", "alice", &[("p", "secret-written-after-narrowing")]);
            let memoised = exec.ctx.read_object_from_attrs_held("ws/g/k/c", &c, &bob()).expect("no fault");
            drop(scope);

            let fresh = exec.ctx.read_object_from_attrs_held("ws/g/k/c", &c, &bob()).expect("no fault");
            assert!(fresh.is_none(), "control: a fresh read is denied under the narrowed anchor, got {fresh:?}");
            assert!(
                memoised.is_none(),
                "bob read ws/g/k/c under an anchor narrowed to owner-only, judged by the stale memo: {memoised:?}"
            );
        }
        /// Under a scope a list is compared once for each record and subject.
        fn a_long_member_list_of_an_anchor_is_compared_once_in_a_scope() {
            let names = |first: &str| {
                let mut l = vec![first.to_string()];
                l.extend((0..100).map(|i| format!("member-{i}")));
                std::rc::Rc::new(crate::store::Attrs::from([("m".to_string(), serde_json::json!(l))]))
            };
            let (with_bob, with_carol) = (names("bob"), names("carol"));
            let policy = crate::policy::ObjectPolicy { read: vec![Subject::Prop("m".into())], ..Default::default() };
            let compares = || crate::policy::LIST_READS.with(std::cell::Cell::get);
            let asks = [(&with_bob, bob(), true), (&with_carol, bob(), false), (&with_bob, carol(), false)];
            let ask_all = || {
                for (record, who, admitted) in &asks {
                    for _ in 0..5 {
                        assert_eq!(anchor_admits_read(&policy, "alice", record, who), *admitted, "{who:?}");
                    }
                }
            };

            let start = compares();
            ask_all();
            assert_eq!(compares() - start, 15, "control: no scope, no reuse");
            let scope = AncestorMemoScope::open();
            let start = compares();
            ask_all();
            assert_eq!(compares() - start, 3);
            ancestor_memo_drop_held();
            assert!(anchor_admits_read(&policy, "alice", &with_bob, &bob()));
            assert_eq!(compares() - start, 4, "dropped with the records");
            drop(scope);
        }
        /// Rows with a parent each read the shared holder and anchor again; what names the caller in the record
        /// before goes with it, for a held record as for one cut to a note.
        fn what_names_the_caller_is_held_for_no_more_than_the_held_records() {
            for bound in [None, Some(1), Some(1 << 20)] {
                let exec = thirty_by_member(true, false);
                let anchor = policy_json(true, &["prop:m"], &["owner"], &["owner"]);
                exec.ctx.store.put_attrs("ws/h", &listing_bob(true, Some(anchor))).expect("seed");
                let scope = AncestorMemoScope::open();
                with_memo(|m| m.bound = bound);
                for i in 0..20 {
                    let row = format!("ws/h/d{i}/r");
                    seed(&exec, &row, "alice", &[("note", "n")]);
                    let got = exec.ctx.read_object_checked(&row, &bob()).expect("no fault").expect("readable");
                    assert_eq!(got.len(), 31, "{bound:?} {row}: {:?}", got.keys());
                    with_memo(|m| {
                        assert!(!m.naming.is_empty(), "{bound:?} {row}: control, the memo is used");
                        let live = m.naming.values().filter(|(record, _)| record.strong_count() > 0).count();
                        assert_eq!(live, m.naming.len(), "{bound:?} {row}: a map outlived its record");
                    });
                }
                drop(scope);
            }
            // A record read again after it was cut to a note.
            let anchor = policy_json(true, &["prop:m"], &["owner"], &["owner"]);
            let read = || {
                let record = std::rc::Rc::new(listing_bob(true, Some(anchor.clone())));
                let (governance, parsed) = Governance::of(&record, true);
                let (inherit, policy) = parsed.unzip();
                Ancestor { governance, record: Some(record), policy, inherit, bytes: 0 }
            };
            let mut memo = AncestorMemo { bound: Some(1 << 20), ..Default::default() };
            memo.keep("ws/h", read());
            memo.note_all(1 << 20);
            let (_, noted) = memo.answer("ws/h", 0, Need::Governance).expect("the note answers");
            let Governance::Anchor(cut) = noted.governance else { panic!("the note keeps its anchor") };
            assert!(memo.naming(&cut, &bob()).contains_key("m"));
            assert_eq!(memo.naming.len(), 1, "control");
            memo.keep("ws/h", read());
            assert_eq!(memo.naming.len(), 0, "the note's map went with the note");
        }
        /// Thirty properties, each read and written by `prop:m`, under `ws/`.
        fn thirty_by_member(inherit: bool, default: bool) -> WasmtimeExecutor {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let mut exec = WasmtimeExecutor::new(store).expect("executor");
            exec.set_policy_inheritance(true);
            for i in 0..30 {
                let by = || Subject::Prop("m".into());
                let mut pd = acl_pdef(&format!("p{i:02}"), PropScope::Instance, by(), by());
                pd.inherit = inherit;
                pd.default = default.then(|| serde_json::json!("d"));
                exec.ctx.registry.insert("ws/", &format!("decl{i}"), verb_owned_by("alice", pd));
            }
            exec
        }
        /// alice's object with bob last in a long list, the thirty properties when `stored`, and `policy`.
        fn listing_bob(stored: bool, policy: Option<String>) -> crate::store::Attrs {
            let mut l: Vec<String> = (0..100).map(|i| format!("member-{i}")).collect();
            l.push("bob".into());
            let mut attrs = crate::store::Attrs::from([
                ("$owner".to_string(), serde_json::json!("alice")),
                ("m".to_string(), serde_json::json!(l)),
            ]);
            attrs.extend(policy.map(|p| ("$policy".to_string(), serde_json::json!(p))));
            attrs.extend((0..30).filter(|_| stored).map(|i| (format!("p{i:02}"), serde_json::json!("v"))));
            attrs
        }
        fn a_member_list_is_read_once_for_all_properties_of_one_object() {
            let reads = || crate::policy::LIST_READS.with(std::cell::Cell::get);
            let open = policy_json(false, &["public"], &["owner"], &["owner"]);
            for (inherit, stored) in [(false, true), (true, false)] {
                let exec = thirty_by_member(inherit, true);
                exec.ctx.store.put_attrs("ws/o", &listing_bob(stored, Some(open.clone()))).expect("seed");
                for (who, shown) in [(bob(), 31), (carol(), 1)] {
                    let start = reads();
                    let got = exec.ctx.read_object_checked("ws/o", &who).expect("no fault").expect("readable");
                    assert_eq!(got.len(), shown, "stored={stored} {who:?}");
                    assert_eq!(reads() - start, 1, "stored={stored} {who:?}");
                }
            }
            // The write lists of one write.
            let exec = thirty_by_member(false, false);
            let current = listing_bob(true, Some(policy_json(false, &["public"], &["public"], &["owner"])));
            let policy = crate::store::object_policy_from_attrs(&current);
            assert!(policy.allows_write_ctx(&carol(), "alice", None), "control: the object policy admits both");
            let incoming: crate::store::Attrs = (0..30).map(|i| (format!("p{i:02}"), serde_json::json!("w"))).collect();
            for (who, admitted) in [(bob(), true), (carol(), false)] {
                let effective = exec.ctx.effective_object_policy("ws/o", &current);
                let start = reads();
                let r = check_object_write(
                    &exec.ctx.registry,
                    "ws/o",
                    &who,
                    &current,
                    &incoming,
                    &effective,
                    WriteFlags::default(),
                );
                assert_eq!(r.is_ok(), admitted, "{who:?}: {r:?}");
                assert_eq!(reads() - start, 1, "{who:?}");
            }
        }
        fn a_member_list_of_a_holder_is_read_once_for_all_inherited_properties() {
            let exec = thirty_by_member(true, false);
            let reads = || crate::policy::LIST_READS.with(std::cell::Cell::get);
            let open_read = policy_json(false, &["public"], &["owner"], &["owner"]);
            let mut holder = listing_bob(true, Some(open_read.clone()));
            holder.extend(["s0", "s1"].map(|n| (n.to_string(), serde_json::json!(["dave"]))));
            exec.ctx.store.put_attrs("ws/h", &holder).expect("seed");
            for row in ["ws/h/a", "ws/h/b"] {
                seed(&exec, row, "alice", &[("note", "n"), ("$policy", &open_read)]);
            }
            let own = policy_json(false, &["prop:m"], &["owner"], &["owner"]);
            for (who, shown, own) in
                [(bob(), 31, None), (carol(), 1, None), (bob(), 31, Some(&own)), (carol(), 1, Some(&own))]
            {
                let mut stored = holder.clone();
                stored.extend(own.map(|p| ("$policy".to_string(), serde_json::json!(p))));
                exec.ctx.store.put_attrs("ws/h", &stored).expect("seed");
                let scope = AncestorMemoScope::open();
                let start = reads();
                for row in ["ws/h/a", "ws/h/b"] {
                    let got = exec.ctx.read_object_checked(row, &who).expect("no fault").expect("readable");
                    assert_eq!(got.len(), shown, "{row} {who:?} {own:?}: {:?}", got.keys());
                }
                assert_eq!(reads() - start, 3, "{who:?} {own:?}: the holder's three lists, once for both rows");
                drop(scope);
            }
            // The holder's own policy refuses whom a property's public rule admits.
            let mut open = acl_pdef("open", PropScope::Instance, Subject::Public, Subject::Public);
            open.inherit = true;
            exec.ctx.registry.insert("ws/", "decl-open", verb_owned_by("alice", open));
            let mut stored = holder.clone();
            stored.insert("$policy".into(), serde_json::json!(own));
            stored.insert("open".into(), serde_json::json!("v"));
            exec.ctx.store.put_attrs("ws/h", &stored).expect("seed");
            for (who, shown) in [(bob(), true), (carol(), false)] {
                let _scope = AncestorMemoScope::open();
                let got = exec.ctx.read_object_checked("ws/h/a", &who).expect("no fault").expect("readable");
                assert_eq!(got.contains_key("open"), shown, "{who:?}: {:?}", got.keys());
            }
            exec.ctx.store.put_attrs("ws/h", &holder).expect("seed");
            // A buffered holder is judged by its buffer, not by what the memo kept of the stored record.
            let _scope = AncestorMemoScope::open();
            let get = |foreign: &ForeignBufs| {
                exec.ctx
                    .object_get_at_checked("ws/h/a", "p00", &bob(), Held { foreign, deleted_bound: None })
                    .expect("no fault")
            };
            let none = ForeignBufs::new();
            assert_eq!(get(&none), Some(serde_json::json!("v")), "control: the stored list names bob");
            let mut attrs = holder.clone();
            attrs.insert("m".into(), serde_json::json!(["dave"]));
            let buffer = ForeignBuf {
                attrs,
                stored: holder.clone(),
                wrote: HashSet::from(["m".to_string()]),
                pending_create: false,
                ancestry_checked: None,
                deleted: false,
                noted: u64::MAX,
                trail: Default::default(),
            };
            assert_eq!(get(&ForeignBufs::from([("ws/h".to_string(), buffer)])), None);
            assert_eq!(get(&none), Some(serde_json::json!("v")));
        }
        /// A holder read fresh is judged by an anchor read after it, not by one memoised for an earlier
        /// row. The holder's own gate walks to the anchor, and that walk starts above the holder's stamp.
        /// The row has its own `$policy`, so only the inherit walk touches ancestors.
        fn a_holder_read_fresh_is_not_judged_by_an_anchor_memoised_earlier() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let mut exec = WasmtimeExecutor::new(store).expect("executor");
            exec.set_policy_inheritance(true);
            let mut pd = acl_pdef("p", PropScope::Instance, Subject::Public, Subject::Public);
            pd.inherit = true;
            exec.ctx.registry.insert("ws/", "decl-p", verb_owned_by("alice", pd));
            seed(&exec, "ws/g", "alice", &[("$policy", &policy_json(true, &["public"], &["owner"], &["owner"]))]);
            seed(&exec, "ws/g/a", "alice", &[("note", "n")]);
            seed(&exec, "ws/g/k", "alice", &[("note", "n")]);
            seed(&exec, "ws/g/k/c", "alice", &[("$policy", &policy_json(false, &["public"], &["owner"], &["owner"]))]);
            let attrs_of = |path: &str| exec.ctx.store.get_attrs(path).expect("attrs");
            let (a, c) = (attrs_of("ws/g/a"), attrs_of("ws/g/k/c"));

            let scope = AncestorMemoScope::open();
            let first = exec.ctx.read_object_from_attrs_held("ws/g/a", &a, &bob()).expect("no fault");
            assert!(first.is_some(), "control: row one is readable while the anchor is public");
            seed(&exec, "ws/g", "alice", &[("$policy", &policy_json(true, &["owner"], &["owner"], &["owner"]))]);
            seed(&exec, "ws/g/k", "alice", &[("p", "secret-after-narrowing")]);
            let memoised = exec.ctx.read_object_from_attrs_held("ws/g/k/c", &c, &bob()).expect("no fault");
            drop(scope);

            let fresh = exec.ctx.read_object_from_attrs_held("ws/g/k/c", &c, &bob()).expect("no fault");
            let has_p =
                |r: &Option<(crate::store::Attrs, Vec<String>)>| r.as_ref().is_some_and(|(a, _)| a.contains_key("p"));
            assert!(!has_p(&fresh), "control: a fresh read hides p under the narrowed anchor, got {fresh:?}");
            assert!(
                !has_p(&memoised),
                "bob read p from ws/g/k under an anchor narrowed to owner-only, judged by the stale memo: {memoised:?}"
            );
        }
        crate::tests::test_support::run_cases!(
            store_fault_on_a_mount_slot_fails_the_inherit_walk_closed,
            a_later_row_is_not_judged_by_an_anchor_memoised_for_an_earlier_row,
            a_holder_read_fresh_is_not_judged_by_an_anchor_memoised_earlier,
            a_long_member_list_of_an_anchor_is_compared_once_in_a_scope,
            what_names_the_caller_is_held_for_no_more_than_the_held_records,
            a_member_list_is_read_once_for_all_properties_of_one_object,
            a_member_list_of_a_holder_is_read_once_for_all_inherited_properties,
        );
    }

    #[test]
    fn a_record_memoised_cases() {
        /// A record memoised as an earlier row's holder, whose own walk stopped there, still reads the
        /// anchor above it fresh when it is later read as a row: the anchor's memo entry predates it.
        fn a_record_memoised_as_a_holder_reads_its_anchor_fresh_as_a_row() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let mut exec = WasmtimeExecutor::new(store).expect("executor");
            exec.set_policy_inheritance(true);
            let mut pd = acl_pdef("p", PropScope::Instance, Subject::Public, Subject::Public);
            pd.inherit = true;
            exec.ctx.registry.insert("ws/", "decl-p", verb_owned_by("alice", pd));
            let own = policy_json(false, &["public"], &["owner"], &["owner"]);
            seed(
                &exec,
                "ws/g",
                "alice",
                &[("$policy", &policy_json(true, &["public"], &["owner"], &["owner"])), ("p", "anchor-old")],
            );
            seed(&exec, "ws/g/a", "alice", &[("note", "n")]);
            seed(&exec, "ws/g/k", "alice", &[("$policy", &own), ("p", "holder-p")]);
            seed(&exec, "ws/g/k/c", "alice", &[("$policy", &own)]);
            let attrs_of = |path: &str| exec.ctx.store.get_attrs(path).expect("attrs");
            let (a, c) = (attrs_of("ws/g/a"), attrs_of("ws/g/k/c"));

            let scope = AncestorMemoScope::open();
            let first = exec.ctx.read_object_from_attrs_held("ws/g/a", &a, &bob()).expect("no fault");
            assert!(first.is_some(), "control: row one is readable while the anchor is public");
            let via_holder = exec.ctx.read_object_from_attrs_held("ws/g/k/c", &c, &bob()).expect("no fault");
            assert!(
                via_holder.as_ref().is_some_and(|(a, _)| a.get("p").and_then(|v| v.as_str()) == Some("holder-p")),
                "control: c inherits p from the holder k, got {via_holder:?}"
            );
            seed(
                &exec,
                "ws/g",
                "alice",
                &[("$policy", &policy_json(true, &["owner"], &["owner"], &["owner"])), ("p", "anchor-secret")],
            );
            seed(&exec, "ws/g/k", "alice", &[("$policy", &own)]);
            let k = attrs_of("ws/g/k");
            let memoised = exec.ctx.read_object_from_attrs_held("ws/g/k", &k, &bob()).expect("no fault");
            drop(scope);

            let fresh = exec.ctx.read_object_from_attrs_held("ws/g/k", &k, &bob()).expect("no fault");
            let has_p =
                |r: &Option<(crate::store::Attrs, Vec<String>)>| r.as_ref().is_some_and(|(a, _)| a.contains_key("p"));
            assert!(!has_p(&fresh), "control: a fresh read hides the anchor's p once it is owner-only, got {fresh:?}");
            assert!(
                !has_p(&memoised),
                "bob read the anchor's p after it was narrowed to owner-only, judged by the stale memo: {memoised:?}"
            );
        }
        /// Siblings under one parent share the parent and the anchor above it: each is read once, because
        /// each cached record was read after the sibling it judges (the rows came from a batch, before the memo).
        fn siblings_under_one_parent_read_the_shared_parent_and_anchor_once() {
            let mem = Arc::new(MemStore::new());
            let fs = crate::tests::fault_store_tests::FaultStore::new(mem);
            let store: Arc<dyn VerbStore> = fs.clone();
            let mut exec = WasmtimeExecutor::new(store).expect("executor");
            exec.set_policy_inheritance(true);
            declare_inherit_props(&exec, "ws/", 1);
            seed(&exec, "ws", "alice", &[("$policy", &policy_json(true, &["public"], &["owner"], &["owner"]))]);
            seed(&exec, "ws/p", "alice", &[("note", "n")]);
            let rows = ["ws/p/a", "ws/p/b", "ws/p/c"];
            for r in rows {
                seed(&exec, r, "alice", &[("note", "n")]);
            }
            let attrs: Vec<_> = rows.iter().map(|r| exec.ctx.store.get_attrs(r).expect("attrs")).collect();

            let before = fs.get_attrs_log().len();
            let scope = AncestorMemoScope::open();
            for (r, a) in rows.iter().zip(&attrs) {
                let got = exec.ctx.read_object_from_attrs_held(r, a, &bob()).expect("no fault");
                assert!(got.is_some(), "{r} is readable under the public anchor");
            }
            drop(scope);
            let log = fs.get_attrs_log()[before..].to_vec();
            let count = |p: &str| log.iter().filter(|x| *x == p).count();
            assert_eq!((count("ws/p"), count("ws")), (1, 1), "shared parent and anchor read once each: {log:?}");
        }
        /// Two nested rows `t/x1/x2/rA/leaf` and `t/x1/x2/rB/leaf` under no anchor, one inheritable property.
        /// Row A: the policy walk reads rA, x2, x1, t (4 reads); the inherit walk hits all four. Row B: its
        /// policy walk reads rB fresh, and x2, x1 and t were memoised before rB, so each is read again
        /// after it (4 reads); the inherit walk then hits all four. Eight reads in all; a memo that let the
        /// earlier x2, x1 and t judge rB would read five.
        fn nested_rows_reread_a_shared_ancestor_after_a_nearer_record() {
            let mem = Arc::new(MemStore::new());
            let fs = crate::tests::fault_store_tests::FaultStore::new(mem);
            let store: Arc<dyn VerbStore> = fs.clone();
            let mut exec = WasmtimeExecutor::new(store).expect("executor");
            exec.set_policy_inheritance(true);
            declare_inherit_props(&exec, "t/", 1);
            let rows = ["t/x1/x2/rA/leaf", "t/x1/x2/rB/leaf"];
            for r in rows {
                seed(&exec, r, "anonymous", &[("note", "n")]);
            }
            let attrs: Vec<_> = rows.iter().map(|r| exec.ctx.store.get_attrs(r).expect("attrs")).collect();

            let before = fs.get_attrs_log().len();
            let scope = AncestorMemoScope::open();
            for (r, a) in rows.iter().zip(&attrs) {
                let got = exec.ctx.read_object_from_attrs_held(r, a, &bob()).expect("no fault");
                assert!(got.is_some(), "{r} is readable with no policy anywhere");
            }
            drop(scope);
            let log = fs.get_attrs_log()[before..].to_vec();
            assert_eq!(log.len(), 8, "four ancestors per row, none judged by an earlier row's read: {log:?}");
            let count = |p: &str| log.iter().filter(|x| *x == p).count();
            assert_eq!((count("t/x1/x2/rA"), count("t/x1/x2/rB")), (1, 1), "each row's parent is read once: {log:?}");
            assert_eq!(
                (count("t/x1/x2"), count("t/x1"), count("t")),
                (2, 2, 2),
                "each shared ancestor is read once per row: {log:?}"
            );
        }
        crate::tests::test_support::run_cases!(
            a_record_memoised_as_a_holder_reads_its_anchor_fresh_as_a_row,
            siblings_under_one_parent_read_the_shared_parent_and_anchor_once,
            nested_rows_reread_a_shared_ancestor_after_a_nearer_record,
        );
    }

    #[test]
    fn explicit_read_bound_pages_cases() {
        /// An explicit small read bound ends the page short with a cursor; the pages together are the
        /// whole listing, in order, each (but the last) non-empty.
        fn explicit_read_bound_pages_a_small_fixture() {
            const N: usize = 20;
            const D: usize = 10;
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            declare_inherit_props(&exec, "t/", 1);
            let mut want: Vec<String> = Vec::new();
            for i in 0..N {
                let p = deep_path(&format!("t/d{i:03}/"), D, "leaf");
                seed(&exec, &p, "anonymous", &[("body", "x")]);
                want.push(p);
            }
            want.sort();
            let mut seen: Vec<String> = Vec::new();
            let mut token: Option<String> = None;
            let mut pages: Vec<usize> = Vec::new();
            for _ in 0..100 {
                let (page, next) = exec
                    .ctx
                    .query_objects_bounded(
                        TokenPlane::Listing,
                        "t/",
                        None,
                        false,
                        None,
                        1000,
                        token.as_deref(),
                        &bob(),
                        10_000,
                        &ReadLimits::default(),
                        50,
                        None,
                        None,
                    )
                    .expect("page");
                pages.push(page.len());
                seen.extend(page.iter().map(|o| o.path.clone()));
                token = next;
                if token.is_none() {
                    break;
                }
            }
            assert!(token.is_none(), "pagination terminates");
            assert!(pages.len() > 1 && pages[0] < N, "a bound of 50 reads must split {N} rows of depth {D}: {pages:?}");
            assert!(pages[..pages.len() - 1].iter().all(|n| *n > 0), "every page but the last has a row: {pages:?}");
            assert_eq!(seen, want, "same rows, same order, no duplicates");
        }
        /// `shape` reads each child's attrs, then walks ancestors once for the whole call.
        fn shape_over_many_children_reads_each_shared_ancestor_once() {
            const N: usize = 50;
            const D: usize = 40;
            let mem = Arc::new(MemStore::new());
            let store: Arc<dyn VerbStore> = mem.clone();
            let exec = WasmtimeExecutor::new(store).expect("executor");
            declare_inherit_props(&exec, "t/", 8);
            let parent = deep_path("t/", D, "parent");
            seed(&exec, &parent, "anonymous", &[("body", "x")]);
            for i in 0..N {
                seed(&exec, &format!("{parent}/c{i:03}"), "anonymous", &[("body", "x")]);
            }
            let before = mem.read_calls();
            let shape = exec.ctx.object_shape_checked(&parent, &bob()).expect("no fault");
            let reads = mem.read_calls() - before;
            assert_eq!(shape.children.len(), N, "every child is listed");
            assert!(
                reads <= 2 * N + 3 * D + 20,
                "{reads} store reads for {N} children at depth {D}; shared ancestors must be read once"
            );
        }
        /// A policy narrowed after chunk one's ancestor walks must govern chunk two's children: the memo
        /// of one chunk may not outlive it into the next chunk's child reads.
        fn shape_does_not_judge_a_later_chunk_by_an_ancestor_memoised_earlier() {
            const CHILDREN: usize = 300;
            let mem = Arc::new(MemStore::new());
            let fs = crate::tests::fault_store_tests::FaultStore::new(mem.clone());
            let store: Arc<dyn VerbStore> = fs.clone();
            let mut exec = WasmtimeExecutor::new(store).expect("executor");
            exec.set_policy_inheritance(true);
            seed(&exec, "ws", "alice", &[("$policy", &policy_json(true, &["public"], &["owner"], &["owner"]))]);
            seed(&exec, "ws/p", "alice", &[("body", "x")]);
            for i in 0..CHILDREN {
                seed(&exec, &format!("ws/p/c{i:03}"), "alice", &[("kind", "secret")]);
            }
            // c256 is the first child of the second chunk (256 per chunk, in path order).
            let park = fs.park_next_get_attrs("ws/p/c256");
            let shape = std::thread::scope(|s| {
                let h = s.spawn(|| exec.ctx.object_shape_checked("ws/p", &bob()).expect("no fault"));
                assert!(
                    park.wait_reached(std::time::Duration::from_secs(20)),
                    "shape never reached the second chunk, so the cell proves nothing"
                );
                let mut ws = BTreeMap::new();
                ws.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
                ws.insert(
                    "$policy".to_string(),
                    serde_json::Value::from(policy_json(true, &["owner"], &["owner"], &["owner"])),
                );
                mem.put_attrs("ws", &ws).expect("narrow the anchor");
                park.release();
                h.join().expect("shape thread")
            });
            assert!(
                shape.children.iter().any(|c| c == "ws/p/c000"),
                "control: the first chunk was judged before the narrowing"
            );
            assert!(
                !shape.children.iter().any(|c| c.as_str() >= "ws/p/c256"),
                "bob listed second-chunk children under an anchor narrowed to owner-only: {} of them",
                shape.children.iter().filter(|c| c.as_str() >= "ws/p/c256").count()
            );
        }
        crate::tests::test_support::run_cases!(
            explicit_read_bound_pages_a_small_fixture,
            shape_over_many_children_reads_each_shared_ancestor_once,
            shape_does_not_judge_a_later_chunk_by_an_ancestor_memoised_earlier,
        );
    }

    // ---- the invocation snapshot's inherit loop shares one ancestor memo ----

    /// A verb declaring `n` unset-by-default `inherit` properties `p0..`, public to read.
    fn snapshot_dv(n: usize) -> DeployedVerb {
        let props = (0..n).map(|i| inh_def(&format!("p{i}"), vec![Subject::Public], vec![Subject::Public])).collect();
        verb_with("alice", props)
    }

    /// Seed `leaf` and every strict ancestor of it, so each ancestor read finds a record.
    fn seed_chain(exec: &WasmtimeExecutor, leaf: &str) {
        for a in ancestor_paths(leaf) {
            seed(exec, &a, "alice", &[("body", "x")]);
        }
        seed(exec, leaf, "alice", &[("body", "x")]);
    }

    #[test]
    fn snapshot_reads_each_ancestor_cases() {
        /// One snapshot reads each ancestor once however many declared `inherit` properties are unset.
        fn snapshot_reads_each_ancestor_once_however_many_inherit_properties_are_unset() {
            const D: usize = 64;
            const P: usize = 16;
            let mem = Arc::new(MemStore::new());
            let store: Arc<dyn VerbStore> = mem.clone();
            let exec = WasmtimeExecutor::new(store).expect("executor");
            declare_inherit_props(&exec, "t/", P);
            let path = deep_path("t/", D, "leaf");
            seed_chain(&exec, &path);
            let dv = snapshot_dv(P);
            let before = mem.read_calls();
            let d = super::try_load_object_snapshot(&exec.ctx, &path, &path, &dv, &alice()).expect("snapshot");
            let reads = mem.read_calls() - before;
            assert!(d.inherited.is_empty(), "nothing holds any property: {:?}", d.inherited);
            assert_eq!(d.inherit_checked.len(), P, "control: every declared property was resolved as inherit");
            assert!(
                reads <= D + 20,
                "{reads} store reads for one snapshot at depth {D} with {P} unset inherit properties"
            );
        }
        /// The memo ends with the snapshot: a later invocation judges the ancestor as stored then.
        fn snapshot_sees_an_ancestor_narrowed_or_emptied_since_the_previous_snapshot() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            exec.ctx.registry.insert(
                "h",
                "decl",
                verb_with("alice", vec![inh_def("pub", vec![Subject::Public], vec![Subject::Public])]),
            );
            let dv = verb_with("alice", vec![inh_def("pub", vec![Subject::Public], vec![Subject::Public])]);
            put_protected(&exec, "h", "alice", r#"{"read":["public"]}"#, &[("pub", "OPEN")]);
            put_protected(&exec, "h/c", "bob", r#"{"read":["public"]}"#, &[("x", "1")]);
            let snap = |who: &Principal| super::load_object_snapshot(&exec.ctx, "h/c", "h/{id}", &dv, who).inherited;
            // Two principals in a row, as a compose chain's snapshots are: both see the open value.
            assert_eq!(snap(&alice()).get("pub").map(|v| v.0.as_str()), Some("h"), "control: alice inherits");
            assert_eq!(snap(&bob()).get("pub").map(|v| v.0.as_str()), Some("h"), "control: bob inherits");
            put_protected(&exec, "h", "alice", r#"{"read":["owner"]}"#, &[("pub", "OPEN")]);
            assert!(snap(&bob()).is_empty(), "the holder's narrowed $policy.read must refuse bob on the next snapshot");
            assert_eq!(snap(&alice()).get("pub").map(|v| v.0.as_str()), Some("h"), "the owner still inherits");
            put_protected(&exec, "h", "alice", r#"{"read":["public"]}"#, &[]);
            assert!(snap(&alice()).is_empty(), "a removed held value must not be served from an earlier snapshot");
        }
        /// No memo stays open on the thread after a snapshot, whether it returned or faulted on an ancestor.
        fn snapshot_leaves_no_ancestor_memo_open_on_return_or_fault() {
            let mem = Arc::new(MemStore::new());
            let fs = crate::tests::fault_store_tests::FaultStore::new(mem.clone());
            let store: Arc<dyn VerbStore> = fs.clone();
            let exec = WasmtimeExecutor::new(store).expect("executor");
            declare_inherit_props(&exec, "t/", 3);
            let path = deep_path("t/", 4, "leaf");
            seed_chain(&exec, &path);
            let dv = snapshot_dv(3);
            let probe = |label: &str| {
                let read = || {
                    exec.ctx
                        .ancestor("t", &mut super::Floor::default(), super::Need::Record)
                        .expect("read")
                        .record
                        .expect("a record")
                };
                let a = read();
                let mut changed = (*a).clone();
                changed.insert("probe".into(), serde_json::Value::from(label.to_string()));
                mem.put_attrs("t", &changed).expect("change the ancestor");
                let b = read();
                assert_eq!(
                    b.get("probe").and_then(|v| v.as_str()),
                    Some(label),
                    "{label}: a memo is still open on the thread, a plain read would see the change"
                );
                assert_eq!(super::ancestor_memo_misses(), 0, "{label}: misses are only counted inside a scope");
            };
            super::try_load_object_snapshot(&exec.ctx, &path, &path, &dv, &alice()).expect("snapshot");
            probe("after-ok");
            fs.fail_get_attrs("t/s/s");
            let err = super::try_load_object_snapshot(&exec.ctx, &path, &path, &dv, &alice());
            assert!(err.is_err(), "control: the ancestor fault fails the snapshot");
            probe("after-fault");
        }
        /// The snapshot's locks cover its own reads and its ancestor reads, and are taken only where they keep a writer out.
        fn snapshot_holds_its_locks_through_the_ancestor_walk_only_where_they_exclude_writers() {
            use crate::coordinator::{Coordinator, FileLockCoordinator, InProcessCoordinator};
            use std::sync::atomic::{AtomicUsize, Ordering};
            let dir = tempfile::tempdir().expect("tempdir");
            let backing: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let coords: [(&str, Arc<dyn Coordinator>, bool); 2] = [
                ("in-process", Arc::new(InProcessCoordinator::new(backing.clone()).expect("coordinator")), true),
                ("flock", Arc::new(FileLockCoordinator::open_server(dir.path(), backing).expect("coordinator")), false),
            ];
            for (name, coord, held) in coords {
                let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
                let store: Arc<dyn VerbStore> = fs.clone();
                let quotas = Arc::new(crate::quota::Quotas::from_env());
                let exec =
                    WasmtimeExecutor::with_backends(store, coord.clone(), quotas, StoreRole::Worker).expect("executor");
                declare_inherit_props(&exec, "t/", 1);
                let path = deep_path("t/", 1, "leaf");
                seed_chain(&exec, &path);
                // 1: free, 2: held.
                let state = |seen: &Arc<AtomicUsize>| {
                    let (seen, lock) = (seen.clone(), coord.lock_for(&path));
                    Box::new(move || seen.store(1 + usize::from(lock.try_lock().is_err()), Ordering::SeqCst))
                };
                let (own, ancestor) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
                fs.after_next_get_attrs(&path, state(&own));
                super::try_load_object_snapshot(&exec.ctx, &path, &path, &snapshot_dv(1), &alice()).expect("snapshot");
                fs.after_next_get_attrs("t", state(&ancestor));
                super::try_load_object_snapshot(&exec.ctx, &path, &path, &snapshot_dv(1), &alice()).expect("snapshot");
                assert_eq!(own.load(Ordering::SeqCst), 1 + usize::from(held), "{name}: the object's own read");
                assert_eq!(ancestor.load(Ordering::SeqCst), 1 + usize::from(held), "{name}: the ancestor read");
            }
        }
        crate::tests::test_support::run_cases!(
            snapshot_holds_its_locks_through_the_ancestor_walk_only_where_they_exclude_writers,
            snapshot_reads_each_ancestor_once_however_many_inherit_properties_are_unset,
            snapshot_sees_an_ancestor_narrowed_or_emptied_since_the_previous_snapshot,
            snapshot_leaves_no_ancestor_memo_open_on_return_or_fault,
        );
    }

    // ---- restact#291 / ADR-0071 A1: sealed cursors ---------------------------

    fn token_chars_ok(t: &str) -> bool {
        !t.is_empty() && t.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    }

    fn token_bytes(t: &str) -> Vec<u8> {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(t).expect("an issued token is base64url, no padding")
    }

    fn has_sub(hay: &[u8], needle: &str) -> bool {
        hay.windows(needle.len()).any(|w| w == needle.as_bytes())
    }

    const DENIED_PATH: &str = "q/2-denied-7f3a";
    const DENIED_ORDER: &str = "secret-order-value-9c1e";

    /// `q/1` (m=a, public), `q/2-denied-7f3a` (m=secret-..., alice-only), `q/3` (m=z, public).
    /// `m` is declared on no verb, so it is public-read and `order_by = "m"` stays effective.
    fn disclosure_fixture() -> WasmtimeExecutor {
        let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
        let exec = WasmtimeExecutor::new(store).expect("executor");
        put_protected(&exec, "q/1", "alice", r#"{"read":["public"]}"#, &[("m", "a")]);
        put_protected(&exec, DENIED_PATH, "alice", r#"{"read":["owner"]}"#, &[("m", DENIED_ORDER)]);
        put_protected(&exec, "q/3", "alice", r#"{"read":["public"]}"#, &[("m", "z")]);
        exec
    }

    #[test]
    fn snapshot_reads_a_mount_cases() {
        /// A secrets-mount slot S is read before the anchor G above it, as an unmemoised walk reads it, so a
        /// fault on S fails closed. When G is reached S turns unreadable: a snapshot that had read S reuses it.
        fn snapshot_reads_a_mount_slot_before_the_anchor_above_it() {
            let mem = Arc::new(MemStore::new());
            let fs = crate::tests::fault_store_tests::FaultStore::new(mem.clone());
            let store: Arc<dyn VerbStore> = fs.clone();
            let mut exec = WasmtimeExecutor::new(store).expect("executor");
            exec.set_policy_inheritance(true);
            exec.set_secrets_mount_pattern(Some("ws/{ws}/secrets/{name}".to_string()));
            let props = vec![
                inh_def("value", vec![Subject::Public], vec![Subject::Public]),
                inh_def("p", vec![Subject::Public], vec![Subject::Public]),
            ];
            exec.ctx.registry.insert("ws", "decl", verb_with("alice", props.clone()));
            let dv = verb_with("alice", props);
            let slot = "ws/w1/secrets/k";
            let bound = "ws/w1/secrets/k/c";
            seed(&exec, "ws", "alice", &[("$policy", &policy_json(true, &["public"], &["owner"], &["owner"]))]);
            seed(&exec, slot, "alice", &[("p", "P")]);
            seed(&exec, bound, "alice", &[("body", "x")]);
            let park = fs.park_next_get_attrs("ws");
            let got = std::thread::scope(|s| {
                let h = s.spawn(|| super::try_load_object_snapshot(&exec.ctx, bound, bound, &dv, &alice()));
                assert!(
                    park.wait_reached(std::time::Duration::from_secs(20)),
                    "the snapshot never read the anchor, so the cell proves nothing"
                );
                fs.fail_get_attrs(slot);
                park.release();
                h.join().expect("snapshot thread")
            });
            let d = got.expect("the slot was read before the anchor, so its later read is the snapshot's own memo");
            assert_eq!(d.inherited.get("p").map(|v| v.0.as_str()), Some(slot), "control: p is inherited from the slot");
        }
        /// The inherited values a snapshot reports over a mixed ancestry: held at several depths, one holder
        /// refused by its `$policy`, one member refused by the declaration's ACL.
        fn snapshot_reports_the_same_inherited_values_over_a_mixed_ancestry() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            let own = || vec![Subject::Owner];
            let props = vec![
                inh_def("a", vec![Subject::Public], own()),
                inh_def("b", vec![Subject::Public], own()),
                inh_def("c", own(), own()),
                inh_def("d", vec![Subject::Public], own()),
                inh_def("e", vec![Subject::Public], own()),
            ];
            exec.ctx.registry.insert("m", "decl", verb_with("alice", props.clone()));
            let dv = verb_with("alice", props);
            let open = r#"{"read":["public"]}"#;
            put_protected(&exec, "m", "alice", open, &[("a", "Am"), ("b", "Bm")]);
            put_protected(&exec, "m/x", "alice", open, &[("c", "Cx")]);
            put_protected(&exec, "m/x/y", "alice", r#"{"read":["owner"]}"#, &[("b", "By"), ("d", "Dy")]);
            put_protected(&exec, "m/x/y/z", "bob", open, &[("body", "1")]);
            let held = |who: &Principal| -> BTreeMap<String, (String, String)> {
                super::load_object_snapshot(&exec.ctx, "m/x/y/z", "m/{id}", &dv, who)
                    .inherited
                    .into_iter()
                    .map(|(k, (holder, v))| (k, (holder, v.as_str().unwrap_or_default().to_string())))
                    .collect()
            };
            let pair = |h: &str, v: &str| (h.to_string(), v.to_string());
            // bob: b skips the owner-only holder m/x/y for m; c is refused by the declaration's owner ACL at m/x;
            // d sits on the owner-only holder with nothing farther; e is held nowhere.
            assert_eq!(
                held(&bob()),
                BTreeMap::from([("a".to_string(), pair("m", "Am")), ("b".to_string(), pair("m", "Bm"))])
            );
            assert_eq!(
                held(&alice()),
                BTreeMap::from([
                    ("a".to_string(), pair("m", "Am")),
                    ("b".to_string(), pair("m/x/y", "By")),
                    ("c".to_string(), pair("m/x", "Cx")),
                    ("d".to_string(), pair("m/x/y", "Dy")),
                ])
            );
        }
        /// The #291 / #380 probe. A capped scan resumes at the last row it EXAMINED, which
        /// here is the row bob may not read. The position must ride in the sealed token only:
        /// not in its text, not in its bytes, and never returned as a row. Run for both
        /// planes, path order and `m` order, both directions.
        fn capped_scan_token_does_not_disclose_the_read_denied_row() {
            let exec = disclosure_fixture();
            for plane_is_query in [false, true] {
                for order in [None, Some("m")] {
                    for descending in [false, true] {
                        let what = format!("query={plane_is_query} order={order:?} desc={descending}");
                        let bob = bob();
                        let run = |token: Option<&str>| -> Result<_, crate::PageTokenError> {
                            if plane_is_query {
                                exec.ctx.query_objects_capped(
                                    TokenPlane::Query,
                                    "q/",
                                    order,
                                    descending,
                                    None,
                                    10,
                                    token,
                                    &bob,
                                    2,
                                )
                            } else {
                                exec.query_objects_capped("q/", order, descending, None, 10, token, &bob, 2)
                            }
                        };
                        let (outer_first, outer_second) = if descending { ("q/3", "q/1") } else { ("q/1", "q/3") };

                        let (rows, tok) = run(None).expect("first page");
                        let paths: Vec<&str> = rows.iter().map(|r| r.path.as_str()).collect();
                        assert_eq!(paths, vec![outer_first], "{what}: only the readable outer row");
                        let tok = tok.unwrap_or_else(|| panic!("{what}: a capped scan returns a token"));

                        // Opaque: neither the text nor the decoded bytes carry the denied row.
                        assert!(token_chars_ok(&tok), "{what}: base64url token: {tok}");
                        let raw = token_bytes(&tok);
                        for needle in [DENIED_PATH, DENIED_ORDER] {
                            assert!(!tok.contains(needle), "{what}: token text contains {needle}");
                            assert!(!has_sub(&raw, needle), "{what}: token bytes contain {needle}");
                        }

                        // The capped position really IS the denied row (the test keeps proving
                        // the precondition: this is exactly what the old plain cursor leaked).
                        let id = QueryIdentity {
                            prefix: "q/",
                            order_by: order,
                            descending,
                            predicate: None,
                            subject: Some("bob"),
                            placed: None,
                        };
                        let plane = if plane_is_query { TokenPlane::Query } else { TokenPlane::Listing };
                        let position = exec
                            .ctx
                            .page_token_key()
                            .open_position(plane, &id, &tok)
                            .expect("the issued token opens under its own binding");
                        let crate::page_token::Position::Capped(at) = position else {
                            panic!("{what}: a capped page seals a capped position");
                        };
                        let value = if order.is_some() { DENIED_ORDER } else { "" };
                        assert_eq!(
                            (at.path.as_str(), at.value.as_str()),
                            (DENIED_PATH, value),
                            "{what}: the sealed position is the denied row"
                        );

                        let (rows, _) = run(Some(&tok)).expect("the issued token is accepted");
                        let paths: Vec<&str> = rows.iter().map(|r| r.path.as_str()).collect();
                        assert_eq!(paths, vec![outer_second], "{what}: the other outer row, never the denied one");
                    }
                }
            }
        }
        crate::tests::test_support::run_cases!(
            snapshot_reads_a_mount_slot_before_the_anchor_above_it,
            snapshot_reports_the_same_inherited_values_over_a_mixed_ancestry,
            capped_scan_token_does_not_disclose_the_read_denied_row,
        );
    }

    /// `ord/1` (m=b), `ord/2` (m=SECRET, sorts first), `ord/3` (m=z): all public-read objects,
    /// so the only thing hiding `m` is its declaration. m order (2,1,3) differs from path order (1,2,3).
    const STALE_SECRET: &str = "0-stale-instance-secret-4b2e";

    fn stale_order_fixture() -> WasmtimeExecutor {
        let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
        let exec = WasmtimeExecutor::new(store).expect("executor");
        for (p, m) in [("ord/1", "b"), ("ord/2", STALE_SECRET), ("ord/3", "z")] {
            // `body` stays readable, so a row survives when `m` is hidden (an empty map drops the row).
            put_protected(&exec, p, "alice", r#"{"read":["public"]}"#, &[("m", m), ("body", "x")]);
        }
        exec
    }

    #[test]
    fn listing_and_query_tokens_cases() {
        /// A listing token is not a query cursor and vice versa, even with identical
        /// prefix, ordering, predicate and caller.
        fn listing_and_query_tokens_are_not_interchangeable() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            let anon = Principal::anonymous();
            seed_rows(&exec, "r/", 6, &["A"]);

            let (_, listing_tok) =
                exec.query_objects("", None, false, None, 2, None, &anon).expect("first listing page");
            let listing_tok = listing_tok.expect("a listing token");
            assert!(
                matches!(
                    exec.ctx.verb_query("", None, false, None, 2, Some(&listing_tok), &anon, None, 64 << 20),
                    Err(crate::PageTokenError::Refused)
                ),
                "a listing token must not resume a verb query"
            );

            let (_, query_tok) =
                exec.ctx.verb_query("", None, false, None, 2, None, &anon, None, 64 << 20).expect("first query page");
            let query_tok = query_tok.expect("a query token");
            assert!(
                matches!(
                    exec.query_objects("", None, false, None, 2, Some(&query_tok), &anon),
                    Err(crate::PageTokenError::Refused)
                ),
                "a query cursor must not resume a listing"
            );
            // Controls: each is accepted on its own plane.
            assert!(exec.query_objects("", None, false, None, 2, Some(&listing_tok), &anon).is_ok());
            assert!(exec.ctx.verb_query("", None, false, None, 2, Some(&query_tok), &anon, None, 64 << 20).is_ok());
        }
        /// The token binds the EFFECTIVE ordering. Minted while `m` is readable on every row (order by `m`);
        /// presented after `m` gains an owner-only ACL, so bob's rows are placed by what he reads on them
        /// and the ordering the token was issued for is gone: refused, not silently re-ordered. A token
        /// minted under the new placement resumes it, and is refused once the ACL is dropped again.
        fn token_is_bound_to_the_effective_ordering() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            for (p, owner, m) in [("ord/1", "alice", "c"), ("ord/2", "bob", "b"), ("ord/3", "alice", "a")] {
                put_protected(&exec, p, owner, r#"{"read":["public"]}"#, &[("m", m), ("body", "x")]);
            }
            let bob = bob();
            let page = |token: Option<&str>| {
                exec.ctx.verb_query("ord/", Some("m"), false, None, 1, token, &bob, None, 64 << 20)
            };
            let (_, tok) = page(None).expect("first page");
            let tok = tok.expect("a token");
            assert!(page(Some(&tok)).is_ok(), "control: the token resumes while `m` is readable on every row");

            exec.ctx.registry.insert(
                "ord",
                "decl",
                verb_owned_by("alice", acl_pdef("m", PropScope::Instance, Subject::Owner, Subject::Owner)),
            );
            assert!(
                matches!(page(Some(&tok)), Err(crate::PageTokenError::Refused)),
                "after `m` became owner-only the effective ordering changed: the earlier token is stale"
            );
            let (rows, tok) = page(None).expect("first page under the new placement");
            assert_eq!(
                rows[0].path, "ord/1",
                "bob reads m on ord/2 only: ord/1 and ord/3 sort as absent, path order first"
            );
            let tok = tok.expect("a token under the new placement");
            let (rows, _) = page(Some(&tok)).expect("a token minted under the new placement resumes it");
            assert_eq!(rows[0].path, "ord/3");

            exec.ctx.registry.remove_exact("ord", "decl");
            assert!(
                matches!(page(Some(&tok)), Err(crate::PageTokenError::Refused)),
                "dropping the ACL changes the effective ordering again: the placed token is stale"
            );
        }
        /// The effective-ordering gate must match the row filter: a `scope: shared` declaration hides
        /// `m` from every instance representation, so a STALE instance value of `m` (written before the
        /// redeploy that made it shared) must neither rank the rows nor ride out as `order_value` or in
        /// the page token. Both planes, both directions.
        fn shared_scope_order_column_never_discloses_a_stale_instance_value() {
            let exec = stale_order_fixture();
            exec.ctx.registry.insert(
                "ord",
                "decl",
                verb_owned_by("alice", acl_pdef("m", PropScope::Shared, Subject::Public, Subject::Public)),
            );
            for plane_is_query in [false, true] {
                for descending in [false, true] {
                    let what = format!("query={plane_is_query} desc={descending}");
                    let bob = bob();
                    let run = |limit: u32, token: Option<&str>| {
                        if plane_is_query {
                            exec.ctx.verb_query("ord/", Some("m"), descending, None, limit, token, &bob, None, 64 << 20)
                        } else {
                            exec.query_objects("ord/", Some("m"), descending, None, limit as usize, token, &bob)
                        }
                        .unwrap_or_else(|e| panic!("{what}: {e:?}"))
                    };
                    let want: Vec<&str> =
                        if descending { vec!["ord/3", "ord/2", "ord/1"] } else { vec!["ord/1", "ord/2", "ord/3"] };

                    let (rows, _) = run(10, None);
                    for r in &rows {
                        assert!(
                            !r.order_value.contains(STALE_SECRET),
                            "{what}: order_value of {} discloses the stale instance value: {}",
                            r.path,
                            r.order_value
                        );
                        assert!(!r.readable.contains_key("m"), "{what}: precondition, {} shows no m", r.path);
                        assert_eq!(r.order_value, "", "{what}: {} reports the absent order-value", r.path);
                    }
                    let paths: Vec<&str> = rows.iter().map(|r| r.path.as_str()).collect();
                    assert_eq!(paths, want, "{what}: rows follow path order, not the hidden m");

                    // A one-row page's continuation token carries no part of the stale value.
                    let (_, tok) = run(1, None);
                    let tok = tok.unwrap_or_else(|| panic!("{what}: a token"));
                    assert!(!tok.contains(STALE_SECRET), "{what}: token text");
                    assert!(!has_sub(&token_bytes(&tok), STALE_SECRET), "{what}: token bytes");
                    let (next, _) = run(1, Some(&tok));
                    assert_eq!(next[0].path, want[1], "{what}: the token resumes in path order");
                }
            }
        }
        crate::tests::test_support::run_cases!(
            listing_and_query_tokens_are_not_interchangeable,
            token_is_bound_to_the_effective_ordering,
            shared_scope_order_column_never_discloses_a_stale_instance_value,
        );
    }

    /// Rows `ord/1` (m=b), `ord/2` (m=SECRET), `ord/3` (m=z) on the given store, all public-read.
    fn order_rows_on(store: Arc<dyn VerbStore>) -> WasmtimeExecutor {
        let exec = WasmtimeExecutor::new(store).expect("executor");
        for (p, m) in [("ord/1", "b"), ("ord/2", STALE_SECRET), ("ord/3", "z")] {
            put_protected(&exec, p, "alice", r#"{"read":["public"]}"#, &[("m", m), ("body", "x")]);
        }
        exec
    }

    #[test]
    fn instance_scope_public_order_cases() {
        /// Guard: an INSTANCE-scope member with a statically public read ACL still orders the page
        /// (the column is not dropped needlessly by the scope rule). No earlier test pins the declared
        /// public case (`token_is_bound_to_the_effective_ordering` leaves `m` undeclared until it
        /// turns owner-only).
        fn instance_scope_public_order_column_still_orders() {
            let exec = stale_order_fixture();
            exec.ctx.registry.insert(
                "ord",
                "decl",
                verb_owned_by("alice", acl_pdef("m", PropScope::Instance, Subject::Public, Subject::Public)),
            );
            for plane_is_query in [false, true] {
                let bob = bob();
                let (rows, _) = if plane_is_query {
                    exec.ctx.verb_query("ord/", Some("m"), false, None, 10, None, &bob, None, 64 << 20)
                } else {
                    exec.query_objects("ord/", Some("m"), false, None, 10, None, &bob)
                }
                .expect("page");
                let got: Vec<(&str, &str)> = rows.iter().map(|r| (r.path.as_str(), r.order_value.as_str())).collect();
                assert_eq!(
                    got,
                    vec![("ord/2", STALE_SECRET), ("ord/1", "b"), ("ord/3", "z")],
                    "query={plane_is_query}: ordered by the readable m"
                );
            }
        }
        /// A column the caller can read on no row (every declaration statically denies it, or it is
        /// shared-scope) orders every row as absent: each reports the order-value text(""), the rows
        /// stay in path order, and `descending` reverses the whole order, the path tie-break included.
        fn column_unreadable_on_every_row_reports_empty_order_value() {
            let (_keep, stores) = all_stores();
            let denials = [
                ("static-deny", PropScope::Instance, Subject::Sub("alice".into())),
                ("shared", PropScope::Shared, Subject::Public),
            ];
            for (backend, store) in stores {
                let exec = order_rows_on(store);
                for (denial, scope, read) in &denials {
                    exec.ctx.registry.insert(
                        "ord",
                        "decl",
                        verb_owned_by("alice", acl_pdef("m", *scope, read.clone(), Subject::Owner)),
                    );
                    let bob = bob();
                    for plane_is_query in [false, true] {
                        for descending in [false, true] {
                            let what = format!("{backend} {denial} query={plane_is_query} desc={descending}");
                            let run = |limit: u32, token: Option<&str>| {
                                if plane_is_query {
                                    exec.ctx.verb_query(
                                        "ord/",
                                        Some("m"),
                                        descending,
                                        None,
                                        limit,
                                        token,
                                        &bob,
                                        None,
                                        64 << 20,
                                    )
                                } else {
                                    exec.query_objects("ord/", Some("m"), descending, None, limit as usize, token, &bob)
                                }
                                .unwrap_or_else(|e| panic!("{what}: {e:?}"))
                            };
                            let want: Vec<&str> = if descending {
                                vec!["ord/3", "ord/2", "ord/1"]
                            } else {
                                vec!["ord/1", "ord/2", "ord/3"]
                            };
                            let (rows, _) = run(10, None);
                            let got: Vec<(&str, &str)> =
                                rows.iter().map(|r| (r.path.as_str(), r.order_value.as_str())).collect();
                            let expect: Vec<(&str, &str)> = want.iter().map(|p| (*p, "")).collect();
                            assert_eq!(got, expect, "{what}: path order, every order-value text(\"\")");

                            // A keyset walk in pages of one visits the same rows in the same order.
                            let mut walked = Vec::new();
                            let mut token: Option<String> = None;
                            for _ in 0..5 {
                                let (page, next) = run(1, token.as_deref());
                                walked.extend(page.iter().map(|r| (r.path.clone(), r.order_value.clone())));
                                token = next;
                                if token.is_none() {
                                    break;
                                }
                            }
                            let expect_walk: Vec<(String, String)> =
                                want.iter().map(|p| (p.to_string(), String::new())).collect();
                            assert_eq!(walked, expect_walk, "{what}: the walk matches the page");
                        }
                    }
                }
            }
        }
        /// A denying declaration that covers other paths hides nothing from an uncovered row: that row is
        /// readable, so it orders on its stored value and reports it, whatever a declaration elsewhere says.
        fn a_denying_declaration_elsewhere_leaves_uncovered_rows_ordered_by_their_value() {
            on_each_store(|backend, store| {
                let exec = order_rows_on(store);
                exec.ctx.registry.insert(
                    "secretz",
                    "decl",
                    verb_owned_by(
                        "alice",
                        acl_pdef("m", PropScope::Instance, Subject::Sub("alice".into()), Subject::Owner),
                    ),
                );
                assert_placement(
                    &exec,
                    backend,
                    "m",
                    "ord/",
                    &bob(),
                    &[("ord/2", STALE_SECRET), ("ord/1", "b"), ("ord/3", "z")],
                    &[],
                );
            });
        }
        crate::tests::test_support::run_cases!(
            instance_scope_public_order_column_still_orders,
            column_unreadable_on_every_row_reports_empty_order_value,
            a_denying_declaration_elsewhere_leaves_uncovered_rows_ordered_by_their_value,
        );
    }

    /// Keeps what the stores of [`all_stores`] stand on alive: the data directory and, when
    /// PostgreSQL is in the set, its scratch database.
    struct StoreSet {
        _dir: tempfile::TempDir,
        #[cfg(feature = "postgres")]
        _pg: Option<PgLeg>,
    }

    /// A scratch database on the server `RESTACT_DATABASE_URL` names, so a placement case sees only its
    /// own rows whatever else runs against the shared database. Dropped with the leg.
    #[cfg(feature = "postgres")]
    struct PgLeg {
        rt: tokio::runtime::Runtime,
        admin: Option<sqlx::PgConnection>,
        name: String,
        pg: Option<crate::pg::PgBackends>,
        _scope: crate::pg::test_support::Scope,
    }

    #[cfg(feature = "postgres")]
    impl PgLeg {
        fn open() -> Option<PgLeg> {
            let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
                assert!(
                    std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                    "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
                );
                eprintln!("SKIP the PostgreSQL leg: RESTACT_DATABASE_URL unset");
                return None;
            };
            let scope = crate::pg::test_support::scope_for(1, crate::pg::test_support::MAX_EXTRA_LOCKERS);
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
            let mut admin = rt.block_on(crate::pg::test_support::raw_connect(&url)).expect("admin connection");
            let name = rt
                .block_on(crate::pg::test_support::create_scratch_database(&mut admin, "plc"))
                .expect("create scratch database");
            let (base, query) = url
                .split_once('?')
                .map(|(a, b)| (a.to_string(), format!("?{b}")))
                .unwrap_or((url.clone(), String::new()));
            let slash = base.rfind('/').expect("database url has a database name");
            let scratch_url = format!("{}/{name}{query}", &base[..slash]);
            let pg = crate::pg::test_support::connect(&scratch_url).expect("connect scratch database");
            Some(PgLeg { rt, admin: Some(admin), name, pg: Some(pg), _scope: scope })
        }

        fn store(&self) -> Arc<dyn VerbStore> {
            self.pg.as_ref().expect("connected").store.clone()
        }
    }

    #[cfg(feature = "postgres")]
    impl Drop for PgLeg {
        fn drop(&mut self) {
            drop(self.pg.take());
            if let Some(mut admin) = self.admin.take() {
                let name = self.name.clone();
                let dropped = self.rt.block_on(async {
                    sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")))
                        .execute(&mut admin)
                        .await
                });
                // A panic here during unwinding would abort the run, so a failed drop only fails a passing test.
                if let Err(e) = dropped {
                    assert!(std::thread::panicking(), "could not drop scratch database {name}: {e}");
                }
            }
        }
    }

    type NamedStores = Vec<(&'static str, Arc<dyn VerbStore>)>;

    /// Mem, Fs and, when `RESTACT_DATABASE_URL` is set, PostgreSQL: a placement rule must hold on every
    /// store, not drift on one.
    fn all_stores() -> (StoreSet, NamedStores) {
        let dir = tempfile::tempdir().expect("tempdir");
        #[allow(unused_mut)]
        let mut stores: Vec<(&'static str, Arc<dyn VerbStore>)> = vec![
            ("mem", Arc::new(MemStore::new())),
            ("fs", Arc::new(crate::store::FsStore::open(dir.path()).expect("FsStore"))),
        ];
        #[cfg(feature = "postgres")]
        let pg = PgLeg::open();
        #[cfg(feature = "postgres")]
        if let Some(leg) = &pg {
            stores.push(("pg", leg.store()));
        }
        (
            StoreSet {
                _dir: dir,
                #[cfg(feature = "postgres")]
                _pg: pg,
            },
            stores,
        )
    }

    /// Runs `f` on each store of [`all_stores`].
    fn on_each_store(mut f: impl FnMut(&str, Arc<dyn VerbStore>)) {
        let (_keep, stores) = all_stores();
        for (backend, store) in stores {
            f(backend, store);
        }
    }

    type Placed = Vec<(String, String)>;

    /// One page ordered by `col` as `(path, order_value)` rows, and the continuation token.
    #[allow(clippy::too_many_arguments)]
    fn placed_page(
        exec: &WasmtimeExecutor,
        plane_is_query: bool,
        col: &str,
        prefix: &str,
        descending: bool,
        who: &Principal,
        limit: u32,
        token: Option<&str>,
    ) -> (Placed, Option<String>) {
        let (rows, next) = if plane_is_query {
            exec.ctx.verb_query(prefix, Some(col), descending, None, limit, token, who, None, 64 << 20)
        } else {
            exec.query_objects(prefix, Some(col), descending, None, limit as usize, token, who)
        }
        .unwrap_or_else(|e| panic!("page: {e:?}"));
        (rows.iter().map(|r| (r.path.clone(), r.order_value.clone())).collect(), next)
    }

    /// The rows `who` gets ordering `prefix` by `col` are `asc` ascending and its reverse descending, on
    /// both planes, as one page and as a keyset walk of one row per page. No token on the walk carries
    /// a value in `hidden` (the stored values `who` may not read), in its text or its decoded bytes.
    fn assert_placement(
        exec: &WasmtimeExecutor,
        backend: &str,
        col: &str,
        prefix: &str,
        who: &Principal,
        asc: &[(&str, &str)],
        hidden: &[&str],
    ) {
        for plane_is_query in [false, true] {
            for descending in [false, true] {
                let what = format!(
                    "{backend} {} query={plane_is_query} desc={descending}",
                    who.subject.as_deref().unwrap_or("anonymous")
                );
                let mut want: Placed = asc.iter().map(|(p, v)| (p.to_string(), v.to_string())).collect();
                if descending {
                    want.reverse();
                }
                let (got, _) = placed_page(exec, plane_is_query, col, prefix, descending, who, 50, None);
                assert_eq!(got, want, "{what}: one page");

                let mut walked: Placed = Vec::new();
                let mut token: Option<String> = None;
                for _ in 0..=want.len() + 1 {
                    let (page, next) =
                        placed_page(exec, plane_is_query, col, prefix, descending, who, 1, token.as_deref());
                    walked.extend(page);
                    token = next;
                    let Some(t) = token.as_deref() else { break };
                    for h in hidden {
                        assert!(!t.contains(h), "{what}: token text carries a hidden value {h}");
                        assert!(!has_sub(&token_bytes(t), h), "{what}: token bytes carry a hidden value {h}");
                    }
                    // The seal hides the bytes, so open it: the position is the last row's effective key.
                    let id = QueryIdentity {
                        prefix,
                        order_by: Some(col),
                        descending,
                        predicate: None,
                        subject: who.subject.as_deref(),
                        placed: Some(crate::page_token::caller_digest(who)),
                    };
                    let plane = if plane_is_query { TokenPlane::Query } else { TokenPlane::Listing };
                    // A caller who may read every row (a static admit) gets a stored-value cursor, which
                    // names nothing hidden; one with hidden rows must hold the placed binding.
                    let key = exec.ctx.page_token_key();
                    let at = match key.open(plane, &id, t) {
                        Ok(at) => at,
                        Err(e) if hidden.is_empty() => key
                            .open(plane, &QueryIdentity { placed: None, ..id }, t)
                            .unwrap_or_else(|e2| panic!("{what}: the token opens under neither binding: {e:?} {e2:?}")),
                        Err(e) => panic!("{what}: the token opens under its own binding: {e:?}"),
                    };
                    let (last_path, last_ov) = walked.last().cloned().expect("a page precedes its token");
                    assert_eq!(
                        (at.path.as_str(), at.order_value.as_str()),
                        (last_path.as_str(), last_ov.as_str()),
                        "{what}: the position is the last row's effective key"
                    );
                    for h in hidden {
                        assert!(
                            !at.order_value.contains(h) && !at.path.contains(h),
                            "{what}: the opened position carries a hidden value {h}"
                        );
                    }
                }
                assert!(token.is_none(), "{what}: the walk ends");
                assert_eq!(walked, want, "{what}: a walk of one row per page");
            }
        }
    }

    const A_C: &str = "m-c-alice-row-7d41";
    const A_A: &str = "m-a-alice-row-9e02";
    const B_B: &str = "m-b-bob-row-2c5f";
    const B_D: &str = "m-d-bob-row-8a13";

    #[test]
    fn readable_column_reports_values_cases() {
        /// Guard: a mixed page. A readable column still ranks on its stored value, and a row that
        /// lacks the property reports text("") and sorts before the valued rows.
        fn readable_column_reports_values_and_absent_rows_report_empty() {
            let (_keep, stores) = all_stores();
            for (backend, store) in stores {
                let exec = WasmtimeExecutor::new(store).expect("executor");
                put_protected(&exec, "mix/1", "alice", r#"{"read":["public"]}"#, &[("m", "b"), ("body", "x")]);
                put_protected(&exec, "mix/2", "alice", r#"{"read":["public"]}"#, &[("body", "x")]);
                put_protected(&exec, "mix/3", "alice", r#"{"read":["public"]}"#, &[("m", "a"), ("body", "x")]);
                exec.ctx.registry.insert(
                    "mix",
                    "decl",
                    verb_owned_by("alice", acl_pdef("m", PropScope::Instance, Subject::Public, Subject::Owner)),
                );
                let bob = bob();
                for plane_is_query in [false, true] {
                    let (rows, _) = if plane_is_query {
                        exec.ctx.verb_query("mix/", Some("m"), false, None, 10, None, &bob, None, 64 << 20)
                    } else {
                        exec.query_objects("mix/", Some("m"), false, None, 10, None, &bob)
                    }
                    .expect("page");
                    let got: Vec<(&str, &str)> =
                        rows.iter().map(|r| (r.path.as_str(), r.order_value.as_str())).collect();
                    assert_eq!(
                        got,
                        vec![("mix/2", ""), ("mix/3", "a"), ("mix/1", "b")],
                        "{backend} query={plane_is_query}"
                    );
                }
            }
        }
        /// An owner-only column: the owner reads and orders on the value, everyone else sees the row's column
        /// as absent (order-value text("")), and a caller who owns nothing sees them all so.
        fn owner_only_column_places_each_row_by_what_the_caller_reads() {
            on_each_store(|backend, store| {
                let exec = WasmtimeExecutor::new(store).expect("executor");
                for (p, owner, m) in
                    [("own/1", "alice", A_C), ("own/2", "bob", B_B), ("own/3", "alice", A_A), ("own/4", "bob", B_D)]
                {
                    put_protected(&exec, p, owner, r#"{"read":["public"]}"#, &[("m", m), ("body", "x")]);
                }
                exec.ctx.registry.insert(
                    "own",
                    "decl",
                    verb_owned_by("alice", acl_pdef("m", PropScope::Instance, Subject::Owner, Subject::Owner)),
                );
                let carol = Principal { subject: Some("carol".into()), ..Default::default() };
                // Path order would be 1,2,3,4: every expectation differs from it.
                assert_placement(
                    &exec,
                    backend,
                    "m",
                    "own/",
                    &bob(),
                    &[("own/1", ""), ("own/3", ""), ("own/2", B_B), ("own/4", B_D)],
                    &[A_C, A_A],
                );
                assert_placement(
                    &exec,
                    backend,
                    "m",
                    "own/",
                    &alice(),
                    &[("own/2", ""), ("own/4", ""), ("own/3", A_A), ("own/1", A_C)],
                    &[B_B, B_D],
                );
                assert_placement(
                    &exec,
                    backend,
                    "m",
                    "own/",
                    &carol,
                    &[("own/1", ""), ("own/2", ""), ("own/3", ""), ("own/4", "")],
                    &[A_C, A_A, B_B, B_D],
                );
            });
        }
        /// A `prop:` column: the subject each row names reads it; the rest of the rows are absent to that caller.
        fn prop_matcher_column_places_each_row_by_what_the_caller_reads() {
            on_each_store(|backend, store| {
                let exec = WasmtimeExecutor::new(store).expect("executor");
                for (p, reader, m) in [
                    ("pr/1", Some("bob"), A_C),
                    ("pr/2", Some("alice"), A_A),
                    ("pr/3", Some("bob"), B_B),
                    ("pr/4", None, B_D),
                ] {
                    let mut body = vec![("m", m), ("body", "x")];
                    if let Some(r) = reader {
                        body.push(("reader", r));
                    }
                    put_protected(&exec, p, "alice", r#"{"read":["public"]}"#, &body);
                }
                exec.ctx.registry.insert(
                    "pr",
                    "decl",
                    verb_owned_by(
                        "alice",
                        acl_pdef("m", PropScope::Instance, Subject::Prop("reader".into()), Subject::Owner),
                    ),
                );
                assert_placement(
                    &exec,
                    backend,
                    "m",
                    "pr/",
                    &bob(),
                    &[("pr/2", ""), ("pr/4", ""), ("pr/3", B_B), ("pr/1", A_C)],
                    &[A_A, B_D],
                );
                assert_placement(
                    &exec,
                    backend,
                    "m",
                    "pr/",
                    &alice(),
                    &[("pr/1", ""), ("pr/3", ""), ("pr/4", ""), ("pr/2", A_A)],
                    &[A_C, B_B, B_D],
                );
            });
        }
        crate::tests::test_support::run_cases!(
            readable_column_reports_values_and_absent_rows_report_empty,
            owner_only_column_places_each_row_by_what_the_caller_reads,
            prop_matcher_column_places_each_row_by_what_the_caller_reads,
        );
    }

    #[test]
    fn a_covered_denying_row_cases() {
        /// A declaration that denies the caller covers some rows and none covers the others: the covered row
        /// sorts as absent, the uncovered rows on their stored value, in one order.
        fn a_covered_denying_row_sorts_among_uncovered_readable_rows() {
            on_each_store(|backend, store| {
                let exec = WasmtimeExecutor::new(store).expect("executor");
                const Z: &str = "m-z-covered-row-3f9a";
                for (p, m) in [("mixd/a/1", Z), ("mixd/b/1", "m-m-uncovered"), ("mixd/b/2", "m-a-uncovered")] {
                    put_protected(&exec, p, "alice", r#"{"read":["public"]}"#, &[("m", m), ("body", "x")]);
                }
                exec.ctx.registry.insert(
                    "mixd/a",
                    "decl",
                    verb_owned_by(
                        "alice",
                        acl_pdef("m", PropScope::Instance, Subject::Sub("alice".into()), Subject::Owner),
                    ),
                );
                assert_placement(
                    &exec,
                    backend,
                    "m",
                    "mixd/",
                    &bob(),
                    &[("mixd/a/1", ""), ("mixd/b/2", "m-a-uncovered"), ("mixd/b/1", "m-m-uncovered")],
                    &[Z],
                );
                assert_placement(
                    &exec,
                    backend,
                    "m",
                    "mixd/",
                    &alice(),
                    &[("mixd/b/2", "m-a-uncovered"), ("mixd/b/1", "m-m-uncovered"), ("mixd/a/1", Z)],
                    &[],
                );
            });
        }
        /// With a secrets mount configured, `value` is hidden only on mount-slot paths: those rows sort as
        /// absent and every other row orders on its `value`.
        fn mount_value_column_places_slot_rows_as_absent_and_the_rest_by_value() {
            const SLOT: &str = "v-z-slot-secret-3f9a";
            on_each_store(|backend, store| {
                let mut exec = WasmtimeExecutor::new(store).expect("executor");
                exec.set_secrets_mount_pattern(Some("ws/{ws}/secrets/{name}".to_string()));
                for (p, v) in
                    [("ws/w1/notes/n1", "v-m-open"), ("ws/w1/notes/n2", "v-a-open"), ("ws/w1/secrets/s1", SLOT)]
                {
                    put_protected(&exec, p, "alice", r#"{"read":["public"]}"#, &[("value", v), ("body", "x")]);
                }
                for who in [alice(), bob()] {
                    assert_placement(
                        &exec,
                        backend,
                        "value",
                        "ws/w1/",
                        &who,
                        &[("ws/w1/secrets/s1", ""), ("ws/w1/notes/n2", "v-a-open"), ("ws/w1/notes/n1", "v-m-open")],
                        &[SLOT],
                    );
                }
            });
        }
        /// Two hidden rows with different stored values are indistinguishable: both sort as "", in path order
        /// whatever their values, ahead of every readable row. Were a hidden value used, `nd/1` ("zzz")
        /// would trail `nd/2` and sort after the readable "0-..." row, which bisection could read off.
        fn hidden_rows_tie_at_empty_by_path_and_never_rank_on_the_hidden_value() {
            const H1: &str = "zzz-hidden-1-5b7c";
            const H2: &str = "aaa-hidden-2-1d9e";
            on_each_store(|backend, store| {
                let exec = WasmtimeExecutor::new(store).expect("executor");
                for (p, owner, m) in [
                    ("nd/1", "bob", H1),
                    ("nd/2", "bob", H2),
                    ("nd/3", "alice", "m-readable-mid"),
                    ("nd/4", "alice", "0-readable-low"),
                ] {
                    put_protected(&exec, p, owner, r#"{"read":["public"]}"#, &[("m", m), ("body", "x")]);
                }
                exec.ctx.registry.insert(
                    "nd",
                    "decl",
                    verb_owned_by("alice", acl_pdef("m", PropScope::Instance, Subject::Owner, Subject::Owner)),
                );
                assert_placement(
                    &exec,
                    backend,
                    "m",
                    "nd/",
                    &alice(),
                    &[("nd/1", ""), ("nd/2", ""), ("nd/4", "0-readable-low"), ("nd/3", "m-readable-mid")],
                    &[H1, H2],
                );
                for plane_is_query in [false, true] {
                    let (rows, _) = if plane_is_query {
                        exec.ctx.verb_query("nd/", Some("m"), false, None, 10, None, &alice(), None, 64 << 20)
                    } else {
                        exec.query_objects("nd/", Some("m"), false, None, 10, None, &alice())
                    }
                    .expect("page");
                    for r in rows.iter().filter(|r| r.path == "nd/1" || r.path == "nd/2") {
                        assert!(!r.readable.contains_key("m"), "{backend}: {} shows no m", r.path);
                    }
                }
            });
        }
        crate::tests::test_support::run_cases!(
            a_covered_denying_row_sorts_among_uncovered_readable_rows,
            mount_value_column_places_slot_rows_as_absent_and_the_rest_by_value,
            hidden_rows_tie_at_empty_by_path_and_never_rank_on_the_hidden_value,
        );
    }

    #[test]
    fn capped_walk_in_m_cases() {
        /// A capped scan in `m` order over a row the caller may not read resumes without the row's value
        /// in any token, and the walk still returns the readable rows in order. Both planes, both directions,
        /// a cap of one and of two rows examined per call.
        fn capped_walk_in_m_order_never_discloses_the_read_denied_row() {
            let exec = disclosure_fixture();
            for plane_is_query in [false, true] {
                for descending in [false, true] {
                    for cap in [1usize, 2] {
                        let what = format!("query={plane_is_query} desc={descending} cap={cap}");
                        let bob = bob();
                        let run = |token: Option<&str>| -> Result<_, crate::PageTokenError> {
                            if plane_is_query {
                                exec.ctx.query_objects_capped(
                                    TokenPlane::Query,
                                    "q/",
                                    Some("m"),
                                    descending,
                                    None,
                                    10,
                                    token,
                                    &bob,
                                    cap,
                                )
                            } else {
                                exec.query_objects_capped("q/", Some("m"), descending, None, 10, token, &bob, cap)
                            }
                        };
                        let mut paths: Vec<String> = Vec::new();
                        let mut token: Option<String> = None;
                        for _ in 0..12 {
                            let (rows, next) = run(token.as_deref()).unwrap_or_else(|e| panic!("{what}: {e:?}"));
                            paths.extend(rows.iter().map(|r| r.path.clone()));
                            token = next;
                            let Some(t) = token.as_deref() else { break };
                            assert!(token_chars_ok(t), "{what}: base64url token");
                            for needle in [DENIED_PATH, DENIED_ORDER] {
                                assert!(!t.contains(needle), "{what}: token text contains {needle}");
                                assert!(!has_sub(&token_bytes(t), needle), "{what}: token bytes contain {needle}");
                            }
                        }
                        assert!(token.is_none(), "{what}: the capped walk ends");
                        let want: Vec<&str> = if descending { vec!["q/3", "q/1"] } else { vec!["q/1", "q/3"] };
                        assert_eq!(paths, want, "{what}: the readable rows, never the denied one");
                    }
                }
            }
        }
        /// Two credentials of one subject can read different rows, so a placed cursor is bound to the roles,
        /// scopes, groups and claims too: one minted under a bare credential is refused under a scoped one.
        fn placed_token_is_bound_to_the_callers_roles_scopes_groups_and_claims() {
            on_each_store(|_backend, store| {
                let exec = WasmtimeExecutor::new(store).expect("executor");
                for (p, owner, m) in [("bnd/1", "alice", "a"), ("bnd/2", "bob", "b"), ("bnd/3", "alice", "c")] {
                    put_protected(&exec, p, owner, r#"{"read":["public"]}"#, &[("m", m), ("body", "x")]);
                }
                exec.ctx.registry.insert(
                    "bnd",
                    "decl",
                    verb_owned_by("alice", acl_pdef("m", PropScope::Instance, Subject::Owner, Subject::Owner)),
                );
                let plain = bob();
                let variants = [
                    Principal { scopes: vec!["s".into()], ..bob() },
                    Principal { roles: vec!["r".into()], ..bob() },
                    Principal { groups: vec!["g".into()], ..bob() },
                    Principal { claims: [("k".to_string(), "v".to_string())].into(), ..bob() },
                ];
                let page = |who: &Principal, token: Option<&str>| {
                    exec.ctx.verb_query("bnd/", Some("m"), false, None, 1, token, who, None, 64 << 20)
                };
                let (_, tok) = page(&plain, None).expect("first page");
                let tok = tok.expect("a token");
                assert!(page(&plain, Some(&tok)).is_ok(), "control: the same credential resumes it");
                for v in &variants {
                    assert!(
                        matches!(page(v, Some(&tok)), Err(crate::PageTokenError::Refused)),
                        "{v:?} must not resume a bare credential's cursor"
                    );
                }
            });
        }
        /// A refreshed token of the same user differs in exp, iat, nbf, jti, auth_time and nonce, none of which
        /// a read ACL can usefully match, so it resumes the cursor; a changed role or a changed matchable claim
        /// does not.
        fn a_placed_cursor_survives_a_token_refresh_but_not_a_change_in_what_the_caller_may_match() {
            on_each_store(|_backend, store| {
                let exec = WasmtimeExecutor::new(store).expect("executor");
                for (p, owner, m) in [("rf/1", "alice", "a"), ("rf/2", "bob", "b"), ("rf/3", "alice", "c")] {
                    put_protected(&exec, p, owner, r#"{"read":["public"]}"#, &[("m", m), ("body", "x")]);
                }
                exec.ctx.registry.insert(
                    "rf",
                    "decl",
                    verb_owned_by("alice", acl_pdef("m", PropScope::Instance, Subject::Owner, Subject::Owner)),
                );
                let minted = |role: &str, dept: &str, n: u64| Principal {
                    roles: vec![role.into()],
                    claims: crate::auth::scalar_claims_from_value(&serde_json::json!({
                        "sub": "bob", "dept": dept, "exp": 9_000_000_000u64 + n, "iat": 1_000 + n, "nbf": 1_000 + n,
                        "jti": format!("id-{n}"), "auth_time": 900 + n, "nonce": format!("n-{n}"),
                    })),
                    ..bob()
                };
                let page = |who: &Principal, token: Option<&str>| {
                    exec.ctx.verb_query("rf/", Some("m"), false, None, 1, token, who, None, 64 << 20)
                };
                let first = minted("editor", "eng", 1);
                let (_, tok) = page(&first, None).expect("first page");
                let tok = tok.expect("a token");
                assert!(page(&minted("editor", "eng", 2), Some(&tok)).is_ok(), "a refreshed token resumes the cursor");
                assert!(
                    matches!(page(&minted("viewer", "eng", 1), Some(&tok)), Err(crate::PageTokenError::Refused)),
                    "a role change is refused"
                );
                assert!(
                    matches!(page(&minted("editor", "ops", 1), Some(&tok)), Err(crate::PageTokenError::Refused)),
                    "a changed claim is refused"
                );
            });
        }
        crate::tests::test_support::run_cases!(
            capped_walk_in_m_order_never_discloses_the_read_denied_row,
            placed_token_is_bound_to_the_callers_roles_scopes_groups_and_claims,
            a_placed_cursor_survives_a_token_refresh_but_not_a_change_in_what_the_caller_may_match,
        );
    }

    #[test]
    fn a_declaration_cases() {
        /// A declaration whose pattern can cover rows under the prefix puts the query on the placed scan, which
        /// examines every row and so fails past the bound where the static scan would end a short page.
        fn a_declaration_that_can_cover_rows_under_the_prefix_places_the_query() {
            for (pattern, prefix) in [
                ("mine/{id}", "mine/"),
                ("mine/{id}/x", "mine/"),
                ("mine", "mine/"),
                ("{t}/{id}", "mine/"),
                ("mine/{id}", ""),
            ] {
                on_each_store(|backend, store| {
                    let exec = WasmtimeExecutor::new(store).expect("executor");
                    for (p, m) in [("mine/1", "d"), ("mine/2", "c"), ("mine/3", "b"), ("mine/4", "a")] {
                        put_protected(&exec, p, "alice", r#"{"read":["public"]}"#, &[("m", m), ("body", "x")]);
                    }
                    exec.ctx.registry.insert(
                        pattern,
                        "decl",
                        verb_owned_by("alice", acl_pdef("m", PropScope::Instance, Subject::Owner, Subject::Owner)),
                    );
                    let got = exec.ctx.query_objects_capped(
                        TokenPlane::Query,
                        prefix,
                        Some("m"),
                        false,
                        None,
                        10,
                        None,
                        &bob(),
                        2,
                    );
                    assert!(
                        matches!(got, Err(crate::PageTokenError::ScanBound)),
                        "{backend}: {pattern} under {prefix:?}: {got:?}"
                    );
                });
            }
        }
        /// A row the caller may not read at all never appears in a placed walk, and its stored value stays out
        /// of every cursor; the other rows place by what the caller may read on each.
        fn placed_walk_skips_an_object_level_denied_row() {
            const SECRET: &str = "m-z-denied-row-5b3e";
            on_each_store(|backend, store| {
                let exec = WasmtimeExecutor::new(store).expect("executor");
                put_protected(&exec, "od/1", "alice", r#"{"read":["public"]}"#, &[("m", "a"), ("body", "x")]);
                put_protected(&exec, "od/2", "alice", r#"{"read":["owner"]}"#, &[("m", SECRET), ("body", "x")]);
                put_protected(&exec, "od/3", "bob", r#"{"read":["public"]}"#, &[("m", "b"), ("body", "x")]);
                put_protected(&exec, "od/4", "alice", r#"{"read":["public"]}"#, &[("m", "c"), ("body", "x")]);
                exec.ctx.registry.insert(
                    "od",
                    "decl",
                    verb_owned_by("alice", acl_pdef("m", PropScope::Instance, Subject::Owner, Subject::Owner)),
                );
                assert_placement(
                    &exec,
                    backend,
                    "m",
                    "od/",
                    &bob(),
                    &[("od/1", ""), ("od/4", ""), ("od/3", "b")],
                    &[SECRET],
                );
                assert_placement(
                    &exec,
                    backend,
                    "m",
                    "od/",
                    &alice(),
                    &[("od/3", ""), ("od/1", "a"), ("od/4", "c"), ("od/2", SECRET)],
                    &[],
                );
            });
        }
        /// A row-dependent declaration of the column outside the queried prefix covers none of its rows, so it
        /// leaves a readable column on the stored-value order: a scan bound smaller than the prefix ends a short
        /// page with a cursor (the static scan), never `ScanBound` (the placed one). Another tenant's
        /// declaration must not move this caller's query onto the scan that examines the whole prefix.
        fn a_row_dependent_declaration_outside_the_prefix_leaves_a_readable_column_on_static_order() {
            on_each_store(|backend, store| {
                let exec = WasmtimeExecutor::new(store).expect("executor");
                for (p, m) in [("mine/1", "d"), ("mine/2", "c"), ("mine/3", "b"), ("mine/4", "a")] {
                    put_protected(&exec, p, "alice", r#"{"read":["public"]}"#, &[("m", m), ("body", "x")]);
                }
                exec.ctx.registry.insert(
                    "theirs/{id}",
                    "decl",
                    verb_owned_by("alice", acl_pdef("m", PropScope::Instance, Subject::Owner, Subject::Owner)),
                );
                let bob = bob();
                for plane in [TokenPlane::Listing, TokenPlane::Query] {
                    let (rows, tok) = exec
                        .ctx
                        .query_objects_capped(plane, "mine/", Some("m"), false, None, 10, None, &bob, 2)
                        .unwrap_or_else(|e| panic!("{backend}: {plane:?}: {e:?}"));
                    let got: Vec<(&str, &str)> =
                        rows.iter().map(|r| (r.path.as_str(), r.order_value.as_str())).collect();
                    assert_eq!(
                        got,
                        vec![("mine/4", "a"), ("mine/3", "b")],
                        "{backend}: {plane:?}: value order, capped"
                    );
                    assert!(tok.is_some(), "{backend}: {plane:?}: a short page carries a cursor");
                }
            });
        }
        crate::tests::test_support::run_cases!(
            a_declaration_that_can_cover_rows_under_the_prefix_places_the_query,
            placed_walk_skips_an_object_level_denied_row,
            a_row_dependent_declaration_outside_the_prefix_leaves_a_readable_column_on_static_order,
        );
    }

    #[test]
    fn a_statically_readable_column_cases() {
        /// A column the caller may read on every row stays an ordered store query on every backend: a page of
        /// two from thirty rows answers under a scan bound of eight, where a scan of the whole prefix would fail
        /// `ScanBound`. Guards the placement from taking over the static case.
        fn a_statically_readable_column_is_ordered_by_the_store_not_by_scanning_the_prefix() {
            on_each_store(|backend, store| {
                let exec = WasmtimeExecutor::new(store).expect("executor");
                for i in 0..30 {
                    put_protected(
                        &exec,
                        &format!("st/{i:02}"),
                        "alice",
                        r#"{"read":["public"]}"#,
                        &[("m", &format!("v{:02}", 29 - i)), ("body", "x")],
                    );
                }
                exec.ctx.registry.insert(
                    "st",
                    "decl",
                    verb_owned_by("alice", acl_pdef("m", PropScope::Instance, Subject::Public, Subject::Owner)),
                );
                for plane in [TokenPlane::Listing, TokenPlane::Query] {
                    let (rows, tok) = exec
                        .ctx
                        .query_objects_capped(plane, "st/", Some("m"), false, None, 2, None, &bob(), 8)
                        .unwrap_or_else(|e| panic!("{backend}: {plane:?}: {e:?}"));
                    let got: Vec<(&str, &str)> =
                        rows.iter().map(|r| (r.path.as_str(), r.order_value.as_str())).collect();
                    assert_eq!(
                        got,
                        vec![("st/29", "v00"), ("st/28", "v01")],
                        "{backend}: {plane:?}: ordered by the stored value"
                    );
                    assert!(tok.is_some(), "{backend}: {plane:?}: more rows follow");
                }
            });
        }
        /// A placed ordering needs every row before it can name the first, so a scan bound smaller than the
        /// prefix fails `ScanBound` on both planes, never a short page that looks like the end; a bound that
        /// fits the prefix answers.
        fn placed_ordering_past_the_scan_bound_fails_instead_of_ending_early() {
            on_each_store(|backend, store| {
                let exec = WasmtimeExecutor::new(store).expect("executor");
                for (p, owner) in [("cap/1", "alice"), ("cap/2", "bob"), ("cap/3", "alice"), ("cap/4", "bob")] {
                    put_protected(&exec, p, owner, r#"{"read":["public"]}"#, &[("m", "v"), ("body", "x")]);
                }
                exec.ctx.registry.insert(
                    "cap",
                    "decl",
                    verb_owned_by("alice", acl_pdef("m", PropScope::Instance, Subject::Owner, Subject::Owner)),
                );
                let bob = bob();
                for plane in [TokenPlane::Listing, TokenPlane::Query] {
                    let run = |cap: usize| {
                        exec.ctx.query_objects_capped(plane, "cap/", Some("m"), false, None, 10, None, &bob, cap)
                    };
                    assert!(
                        matches!(run(3), Err(crate::PageTokenError::ScanBound)),
                        "{backend}: {plane:?} cap below the prefix"
                    );
                    let (rows, tok) =
                        run(4).unwrap_or_else(|e| panic!("{backend}: {plane:?} cap at the prefix: {e:?}"));
                    assert_eq!(rows.len(), 4, "{backend}: {plane:?}");
                    assert!(tok.is_none(), "{backend}: {plane:?}");
                }
            });
        }
        /// A reserved `$` ordering column is an empty page BEFORE the token is looked at
        /// (restact#261 check order), not an error.
        fn reserved_order_column_is_an_empty_page_even_with_a_garbage_token() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            seed_rows(&exec, "rows/", 3, &["A"]);
            let anon = Principal::anonymous();
            let (rows, next) = exec
                .ctx
                .verb_query("rows/", Some("$owner"), false, None, 10, Some("garbage"), &anon, None, 64 << 20)
                .expect("an empty page, not a refusal");
            assert!(rows.is_empty() && next.is_none());
            let (rows, next) = exec
                .query_objects("rows/", Some("$owner"), false, None, 10, Some("garbage"), &anon)
                .expect("the listing plane agrees");
            assert!(rows.is_empty() && next.is_none());
        }
        crate::tests::test_support::run_cases!(
            a_statically_readable_column_is_ordered_by_the_store_not_by_scanning_the_prefix,
            placed_ordering_past_the_scan_bound_fails_instead_of_ending_early,
            reserved_order_column_is_an_empty_page_even_with_a_garbage_token,
        );
    }

    #[test]
    fn executors_over_one_store_cases() {
        /// The key lives in the store: two executors over one data dir (the parent and an
        /// isolation worker) accept each other's tokens, and so does a later restart. Two
        /// separate stores mint separate keys and refuse each other's.
        fn executors_over_one_store_agree_on_the_key_and_separate_stores_do_not() {
            let dir = tempfile::tempdir().unwrap();
            let open = || -> WasmtimeExecutor {
                let store: Arc<dyn VerbStore> = Arc::new(crate::store::FsStore::open(dir.path()).unwrap());
                WasmtimeExecutor::new(store).expect("executor")
            };
            let anon = Principal::anonymous();
            let first = open();
            seed_rows(&first, "rows/", 6, &["A"]);
            let second = open();
            let (_, tok1) = first.query_objects("rows/", None, false, None, 2, None, &anon).unwrap();
            let tok1 = tok1.expect("token from the first executor");
            let (rows, _) = second
                .query_objects("rows/", None, false, None, 2, Some(&tok1), &anon)
                .expect("the second executor over the same dir accepts it");
            assert_eq!(rows.len(), 2);
            let (_, tok2) = second.query_objects("rows/", None, false, None, 2, None, &anon).unwrap();
            assert!(first.query_objects("rows/", None, false, None, 2, Some(&tok2.unwrap()), &anon).is_ok());

            drop(first);
            drop(second);
            let third = open();
            assert!(
                third.query_objects("rows/", None, false, None, 2, Some(&tok1), &anon).is_ok(),
                "a token issued before a restart is accepted after it"
            );

            let a = WasmtimeExecutor::new(Arc::new(MemStore::new()) as Arc<dyn VerbStore>).unwrap();
            let b = WasmtimeExecutor::new(Arc::new(MemStore::new()) as Arc<dyn VerbStore>).unwrap();
            seed_rows(&a, "rows/", 6, &["A"]);
            seed_rows(&b, "rows/", 6, &["A"]);
            let (_, ta) = a.query_objects("rows/", None, false, None, 2, None, &anon).unwrap();
            assert!(
                matches!(
                    b.query_objects("rows/", None, false, None, 2, Some(&ta.unwrap()), &anon),
                    Err(crate::PageTokenError::Refused)
                ),
                "a token from another store's key is refused"
            );
        }
        /// Acceptance criterion #1 (data-plane If-Match leg): many threads each do a
        /// read → conditional `object_put` (If-Match) retry against ONE object, each
        /// bumping a numeric counter property. With the check-and-write atomic under the
        /// lock, exactly every increment lands (final == total attempts); a lost update
        /// would leave the counter short.
        fn if_match_retry_loop_has_no_lost_updates_under_contention() {
            if_match_retry_loop(None);
        }
        /// ADR-0148, `etag_policy_tests` cell 12 variant: the same loop with `ctr/1` storing a `$policy` (which the tag now
        /// covers), the map and the tag taken from ONE snapshot. A tag computed from the readable map
        /// alone would miss its own `If-Match` and spin forever.
        fn if_match_retry_loop_has_no_lost_updates_when_the_object_stores_a_policy() {
            if_match_retry_loop(Some(r#"{"read":["public"],"write":["public"],"delete":["public"]}"#));
        }
        crate::tests::test_support::run_cases!(
            executors_over_one_store_agree_on_the_key_and_separate_stores_do_not,
            if_match_retry_loop_has_no_lost_updates_under_contention,
            if_match_retry_loop_has_no_lost_updates_when_the_object_stores_a_policy,
        );
    }

    fn if_match_retry_loop(policy: Option<&str>) {
        let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
        let exec = Arc::new(WasmtimeExecutor::new(store.clone()).expect("executor"));
        let anon = Principal::anonymous();
        let mut seed = BTreeMap::new();
        seed.insert("n".to_string(), serde_json::Value::from("0".to_string()));
        if let Some(p) = policy {
            seed.insert("$policy".to_string(), serde_json::Value::from(p.to_string()));
        }
        exec.object_put("ctr/1", &anon, seed, None).expect("seed");
        if policy.is_some() {
            assert!(store.get_attrs("ctr/1").unwrap().contains_key("$policy"), "control: the policy is stored");
        }

        const WRITERS: usize = 8;
        const PER_WRITER: usize = 25;
        let mut handles = Vec::new();
        for _ in 0..WRITERS {
            let exec = Arc::clone(&exec);
            handles.push(std::thread::spawn(move || {
                let who = Principal::anonymous();
                for _ in 0..PER_WRITER {
                    loop {
                        let (cur, tag) =
                            exec.ctx().read_object_tagged_checked("ctr/1", &who).expect("no fault").expect("readable");
                        let n: u64 = cur.str_of("n").unwrap().parse().unwrap();
                        let mut next = BTreeMap::new();
                        next.insert("n".to_string(), serde_json::Value::from((n + 1).to_string()));
                        match exec.object_put("ctr/1", &who, next, Some(crate::Preconditions::if_match_value(&tag))) {
                            Ok(_) => break,
                            Err(InvokeError::PreconditionFailed(_)) => continue,
                            Err(e) => panic!("unexpected error: {e:?}"),
                        }
                    }
                }
            }));
        }
        for h in handles {
            h.join().expect("writer thread");
        }
        let final_n: u64 = exec.object_get("ctr/1", &anon).unwrap().str_of("n").unwrap().parse().unwrap();
        assert_eq!(
            final_n,
            (WRITERS * PER_WRITER) as u64,
            "every conditional increment landed — no lost updates under If-Match"
        );
    }

    // ---- Prefix-inherited object policy (ADR-0062) --------------------------

    /// A host with prefix-policy inheritance enabled (the resolver walks anchors).
    fn exec_inherit() -> WasmtimeExecutor {
        let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
        let mut exec = WasmtimeExecutor::new(store).expect("executor");
        exec.set_policy_inheritance(true);
        exec
    }

    /// A `$policy` JSON string. `marked` writes the `inherit:true` anchor marker.
    fn policy_json(marked: bool, read: &[&str], write: &[&str], delete: &[&str]) -> String {
        let mut rec = serde_json::Map::new();
        if marked {
            rec.insert("inherit".into(), serde_json::Value::Bool(true));
        }
        rec.insert("read".into(), serde_json::json!(read));
        rec.insert("write".into(), serde_json::json!(write));
        rec.insert("delete".into(), serde_json::json!(delete));
        serde_json::Value::Object(rec).to_string()
    }

    /// Seed an object's attrs directly in the store (bypasses the write gate) so a
    /// test can plant a governing anchor / pre-existing descendant with an explicit
    /// `$owner`, independent of first-writer-owns timing.
    fn seed(exec: &WasmtimeExecutor, path: &str, owner: &str, extra: &[(&str, &str)]) {
        let mut attrs = BTreeMap::new();
        attrs.insert("$owner".to_string(), serde_json::Value::from(owner.to_string()));
        for (k, v) in extra {
            attrs.insert(k.to_string(), serde_json::Value::from(v.to_string()));
        }
        exec.ctx.store.put_attrs(path, &attrs).expect("seed");
    }

    #[test]
    fn nearest_marked_anchor_skips_cases() {
        fn nearest_marked_anchor_skips_unmarked_and_honors_nearest() {
            let exec = exec_inherit();
            // ws (marked) → ws/team (UNMARKED) → ws/team/p1 (target).
            seed(&exec, "ws", "alice", &[("$policy", &policy_json(true, &["owner"], &["owner"], &["owner"]))]);
            seed(&exec, "ws/team", "alice", &[("$policy", &policy_json(false, &["public"], &["owner"], &["owner"]))]);
            // From ws/team/p1 the nearest MARKED anchor is ws (ws/team is unmarked → skipped).
            let (anchor, _) = exec.ctx.nearest_marked_anchor("ws/team/p1").expect("walk").expect("anchor");
            assert_eq!(anchor, "ws");
            // A second marked anchor NEARER wins.
            seed(&exec, "ws/team", "alice", &[("$policy", &policy_json(true, &["owner"], &["owner"], &["owner"]))]);
            let (anchor2, _) = exec.ctx.nearest_marked_anchor("ws/team/p1").expect("walk").expect("anchor");
            assert_eq!(anchor2, "ws/team", "the nearest of two marked ancestors wins");
        }
        fn feature_off_never_walks_and_child_is_public() {
            // Same seed, feature OFF: no anchor is ever resolved, so an `anonymous` child with no `$policy`
            // stays world-readable.
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor"); // inheritance OFF
            seed(&exec, "ws", "alice", &[("$policy", &policy_json(true, &["owner"], &["owner"], &["owner"]))]);
            seed(&exec, "ws/p1", "anonymous", &[("body", "secret")]);
            assert!(exec.ctx.nearest_marked_anchor("ws/p1").expect("walk").is_none(), "feature off → never walks");
            assert!(
                exec.object_get("ws/p1", &bob()).is_some(),
                "with the feature off a policy-less child stays world-readable"
            );
        }
        fn read_inheritance_hides_child_from_stranger_at_depth() {
            let exec = exec_inherit();
            // alice owns a private workspace root (marked, owner-only on every dim).
            seed(&exec, "ws", "alice", &[("$policy", &policy_json(true, &["owner"], &["owner"], &["owner"]))]);
            // Policy-less descendants at depth 2 and 3, owned by alice (created via the
            // admitted path in other tests; seeded here for directness).
            seed(&exec, "ws/pages/p1", "alice", &[("body", "hi")]);
            seed(&exec, "ws/pages/p1/blocks/b1", "alice", &[("text", "deep")]);
            // A policy-less SIBLING tree outside the anchor stays public.
            seed(&exec, "other/x1", "anonymous", &[("body", "public")]);

            // Stranger: child is absent-indistinguishable (None → 404) at both depths.
            assert!(exec.object_get("ws/pages/p1", &bob()).is_none());
            assert!(exec.object_get("ws/pages/p1/blocks/b1", &bob()).is_none());
            // Anchor owner reads through.
            assert!(exec.object_get("ws/pages/p1", &alice()).is_some());
            assert!(exec.object_get("ws/pages/p1/blocks/b1", &alice()).is_some());
            // The sibling tree is unaffected — bob reads it.
            assert!(exec.object_get("other/x1", &bob()).is_some());
            // get-at honors the inherited gate too.
            assert!(exec.ctx.object_get_at("ws/pages/p1", "body", &bob()).is_none());
            assert_eq!(
                exec.ctx.object_get_at("ws/pages/p1", "body", &alice()).as_ref().and_then(|v| v.as_str()),
                Some("hi")
            );
        }
        crate::tests::test_support::run_cases!(
            nearest_marked_anchor_skips_unmarked_and_honors_nearest,
            feature_off_never_walks_and_child_is_public,
            read_inheritance_hides_child_from_stranger_at_depth,
        );
    }

    #[test]
    fn owner_matcher_resolves_cases() {
        fn owner_matcher_resolves_against_the_anchor_not_the_child() {
            let exec = exec_inherit();
            // alice's private root; a block first-written by editor bob (so $owner=bob),
            // but the inherited `delete=[owner]` must answer as ALICE.
            seed(
                &exec,
                "ws",
                "alice",
                &[("$policy", &policy_json(true, &["owner", "sub:bob"], &["owner", "sub:bob"], &["owner"]))],
            );
            seed(&exec, "ws/b1", "bob", &[("text", "bob wrote this")]);
            // read/write admit bob (editor). delete is owner-only → resolves to ALICE.
            assert!(exec.object_get("ws/b1", &bob()).is_some(), "editor bob may read");
            assert!(
                exec.object_delete("ws/b1", &bob(), crate::wasm_exec::CascadeMode::None, None).is_err(),
                "delete=[owner] resolves to the anchor owner (alice), not the block's own $owner (bob)"
            );
            assert!(
                exec.object_delete("ws/b1", &alice(), crate::wasm_exec::CascadeMode::None, None).is_ok(),
                "the anchor owner alice may delete a block bob authored (revoke means revoke)"
            );
        }
        fn own_policy_beats_the_anchor_in_both_directions() {
            let exec = exec_inherit();
            seed(&exec, "ws", "alice", &[("$policy", &policy_json(true, &["owner"], &["owner"], &["owner"]))]);
            // A child MORE OPEN than the anchor (own public-read policy) is readable by bob.
            seed(
                &exec,
                "ws/open",
                "alice",
                &[("$policy", &policy_json(false, &["public"], &["owner"], &["owner"])), ("body", "x")],
            );
            assert!(exec.object_get("ws/open", &bob()).is_some(), "own public-read policy wins over the anchor");
            // A stored own policy that names no `read` still beats the anchor, and admits only the child's owner.
            seed(&exec, "ws/closed", "bob", &[("$policy", "{}"), ("body", "y")]);
            assert!(exec.object_get("ws/closed", &bob()).is_some(), "the child's own owner reads it");
            assert!(exec.object_get("ws/closed", &alice()).is_none(), "the anchor's owner does not");
        }
        fn creation_gate_admits_editor_denies_stranger() {
            let exec = exec_inherit();
            // Editor bob admitted to write; stranger carol not.
            seed(
                &exec,
                "ws",
                "alice",
                &[("$policy", &policy_json(true, &["owner", "sub:bob"], &["owner", "sub:bob"], &["owner"]))],
            );
            let carol = Principal { subject: Some("carol".into()), ..Default::default() };
            // Stranger first-write under the governed tree is refused; because carol also
            // cannot READ the tree, the denial is absent-indistinguishable (NotFound).
            let mut a = BTreeMap::new();
            a.insert("body".to_string(), serde_json::Value::from("sneak".to_string()));
            match exec.object_put("ws/new1", &carol, a, None) {
                Err(InvokeError::NotFound) => {}
                other => panic!("stranger create must be NotFound (absent-indistinguishable), got {other:?}"),
            }
            // Admitted editor bob creates, and becomes the new object's own `$owner`.
            let mut b = BTreeMap::new();
            b.insert("body".to_string(), serde_json::Value::from("legit".to_string()));
            exec.object_put("ws/new2", &bob(), b, None).expect("editor admitted to create");
            assert_eq!(exec.object_owner("ws/new2").unwrap().as_deref(), Some("bob"), "creator owns the new object");
        }
        crate::tests::test_support::run_cases!(
            owner_matcher_resolves_against_the_anchor_not_the_child,
            own_policy_beats_the_anchor_in_both_directions,
            creation_gate_admits_editor_denies_stranger,
        );
    }

    // ---- ADR-0085: governed creation (an ungoverned create needs a $policy) ----

    /// A host with BOTH prefix-policy inheritance AND the governed-creation gate
    /// enabled (ADR-0085 D2's boot interlock — the gate requires inheritance).
    fn exec_governed() -> WasmtimeExecutor {
        let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
        let mut exec = WasmtimeExecutor::new(store).expect("executor");
        exec.set_policy_inheritance(true);
        exec.set_governed_creation(true);
        exec
    }

    #[test]
    fn manage_tightening_gates_descendant_cases() {
        fn manage_tightening_gates_descendant_policy_writes() {
            let exec = exec_inherit();
            seed(
                &exec,
                "ws",
                "alice",
                &[("$policy", &policy_json(true, &["owner", "sub:bob"], &["owner", "sub:bob"], &["owner"]))],
            );
            seed(&exec, "ws/b1", "bob", &[("text", "t")]);
            // Editor bob (admitted to WRITE by the anchor) may NOT rewrite the child's
            // own `$policy` to un-private it — that is a MANAGE act (anchor owner only).
            let mut open = BTreeMap::new();
            open.insert(
                "$policy".to_string(),
                serde_json::Value::from(policy_json(false, &["public"], &["owner"], &["owner"])),
            );
            assert!(
                exec.object_put("ws/b1", &bob(), open.clone(), None).is_err(),
                "an editor admitted to write cannot manage a governed child's $policy"
            );
            // The anchor owner alice CAN.
            exec.object_put("ws/b1", &alice(), open, None).expect("anchor owner may manage the child policy");
            // And now the child is public (the override took effect).
            assert!(exec.object_get("ws/b1", &Principal::anonymous()).is_some());
        }
        fn governed_creation_flag_off_is_byte_identical() {
            // policy_inheritance ON, governed_creation OFF (the default): a bare
            // create at a path NO anchor covers succeeds for any principal, exactly
            // as pre-ADR-0085 — the gate must be an opt-in addition, not a change to
            // the inheritance feature's own default behavior.
            let exec = exec_inherit();
            let mut a = BTreeMap::new();
            a.insert("body".to_string(), serde_json::Value::from("whatever".to_string()));
            exec.object_put("zzz/never/seen", &bob(), a, None)
                .expect("gate off: an ungoverned bare create is unconditionally admitted");
            assert_eq!(exec.object_owner("zzz/never/seen").unwrap().as_deref(), Some("bob"));
        }
        fn governed_creation_refuses_bare_ungoverned_create() {
            // Gate ON, no anchor governs the path, and the write carries no $policy:
            // refused (ADR-0085 D1 branch 3 / D5 — a plain 403, never 404, since no
            // anchor exists to mirror a read-denial 404 against).
            let exec = exec_governed();
            let mut a = BTreeMap::new();
            a.insert("body".to_string(), serde_json::Value::from("sneak".to_string()));
            match exec.object_put("zzz/never/seen", &bob(), a, None) {
                Err(InvokeError::Forbidden(msg)) => {
                    assert!(
                        msg.contains("zzz/never/seen") && msg.contains("governing anchor") && msg.contains("$policy"),
                        "message should name the path and the two admitted shapes: {msg}"
                    );
                }
                other => panic!("expected Forbidden (403), got {other:?}"),
            }
            assert!(exec.object_owner("zzz/never/seen").unwrap().is_none(), "the refused create must not exist");
        }
        crate::tests::test_support::run_cases!(
            manage_tightening_gates_descendant_policy_writes,
            governed_creation_flag_off_is_byte_identical,
            governed_creation_refuses_bare_ungoverned_create,
        );
    }

    #[test]
    fn governed_creation_cases() {
        fn governed_creation_admits_self_anchoring_marked() {
            // Gate ON, no anchor governs the path, but the CREATING WRITE carries its
            // own `$policy` (marked `inherit:true`): admitted (self-anchoring),
            // first-writer-owns stamps $owner, and — because it's MARKED — it also
            // becomes a governing anchor for its own subtree.
            let exec = exec_governed();
            let mut a = BTreeMap::new();
            a.insert(
                "$policy".to_string(),
                serde_json::Value::from(policy_json(true, &["owner"], &["owner"], &["owner"])),
            );
            exec.object_put("ws2", &bob(), a, None).expect("self-anchoring create is admitted");
            assert_eq!(exec.object_owner("ws2").unwrap().as_deref(), Some("bob"));
            // A subsequent policy-less descendant is governed by ws2 (marked anchor).
            let (anchor, _) = exec.ctx.nearest_marked_anchor("ws2/child").expect("walk").expect("ws2 is now an anchor");
            assert_eq!(anchor, "ws2");
        }
        fn governed_creation_admits_self_anchoring_unmarked() {
            // Gate ON, no anchor governs the path, the creating write carries an
            // EXPLICIT but UNMARKED `$policy` (no `inherit:true`): admitted — the
            // gate does not require the strict-marked reading (ADR-0085 D1's
            // deliberate loosening from the consumer ruling's literal wording) —
            // but it does NOT become a governing anchor (it self-governs only
            // itself, ADR-0062's own unmarked-anchor rule).
            let exec = exec_governed();
            let mut a = BTreeMap::new();
            a.insert(
                "$policy".to_string(),
                serde_json::Value::from(policy_json(false, &["public"], &["owner"], &["owner"])),
            );
            exec.object_put("plain", &bob(), a, None).expect("unmarked self-anchoring create is admitted");
            assert_eq!(exec.object_owner("plain").unwrap().as_deref(), Some("bob"));
            assert!(
                exec.ctx.nearest_marked_anchor("plain/child").expect("walk").is_none(),
                "an UNMARKED self-anchoring record governs only itself, not a subtree"
            );
        }
        fn governed_creation_rule5_unaffected_under_gate() {
            // Gate ON, a marked anchor DOES govern the path: rule 5 applies exactly
            // as without the gate (byte-identical branch — ADR-0085 D6). Mirrors
            // `creation_gate_admits_editor_denies_stranger` but with the gate on.
            let exec = exec_governed();
            seed(
                &exec,
                "ws",
                "alice",
                &[("$policy", &policy_json(true, &["owner", "sub:bob"], &["owner", "sub:bob"], &["owner"]))],
            );
            let carol = Principal { subject: Some("carol".into()), ..Default::default() };
            let mut a = BTreeMap::new();
            a.insert("body".to_string(), serde_json::Value::from("sneak".to_string()));
            match exec.object_put("ws/new1", &carol, a, None) {
                Err(InvokeError::NotFound) => {}
                other => panic!("stranger create under a governed anchor must still be NotFound, got {other:?}"),
            }
            let mut b = BTreeMap::new();
            b.insert("body".to_string(), serde_json::Value::from("legit".to_string()));
            exec.object_put("ws/new2", &bob(), b, None).expect("editor admitted to create under the gate too");
            assert_eq!(exec.object_owner("ws/new2").unwrap().as_deref(), Some("bob"));
        }
        crate::tests::test_support::run_cases!(
            governed_creation_admits_self_anchoring_marked,
            governed_creation_admits_self_anchoring_unmarked,
            governed_creation_rule5_unaffected_under_gate,
        );
    }

    #[test]
    fn governed_creation_blob_create_cases() {
        fn governed_creation_blob_create_refuses_ungoverned_under_gate() {
            // A binary PUT can never carry `$policy` — the self-anchoring branch is
            // structurally unavailable to it, so an ungoverned blob create always
            // refuses under the gate; a governed one proceeds under rule 5 unaffected.
            let exec = exec_governed();
            match exec.object_put_blob("zzz/blob", &bob(), "application/octet-stream", vec![1, 2, 3], None) {
                Err(InvokeError::Forbidden(_)) => {}
                other => panic!("ungoverned blob create must refuse under the gate, got {other:?}"),
            }
            seed(
                &exec,
                "ws",
                "alice",
                &[("$policy", &policy_json(true, &["owner", "sub:bob"], &["owner", "sub:bob"], &["owner"]))],
            );
            exec.object_put_blob("ws/blob", &bob(), "application/octet-stream", vec![4, 5, 6], None)
                .expect("a governed-anchor blob create is unaffected by the gate");
        }
        fn governed_creation_existing_object_write_unaffected() {
            // The gate governs CREATION only (ADR-0085 D7 — no migration, no
            // retro-enforcement): a write to a PRE-EXISTING ungoverned object (however
            // it was born) is untouched by the gate.
            let exec = exec_governed();
            seed(&exec, "zzz/pre-existing", "alice", &[("body", "old")]);
            let mut a = BTreeMap::new();
            a.insert("body".to_string(), serde_json::Value::from("new".to_string()));
            exec.object_put("zzz/pre-existing", &alice(), a, None)
                .expect("a write to an already-owned object skips the creation gate entirely");
        }
        /// (a) The anchor's own owner may rewrite its marked `$policy` AND clear the mark.
        fn adr64_anchor_owner_may_rewrite_and_clear_marked_policy() {
            let exec = exec_inherit();
            seed(
                &exec,
                "ws",
                "alice",
                &[("$policy", &policy_json(true, &["owner", "sub:bob"], &["owner", "sub:bob"], &["owner"]))],
            );
            // Rewrite: alice narrows the grant matrix.
            let mut rewrite = BTreeMap::new();
            rewrite.insert(
                "$policy".to_string(),
                serde_json::Value::from(policy_json(true, &["owner"], &["owner"], &["owner"])),
            );
            exec.object_put("ws", &alice(), rewrite, None)
                .expect("the anchor's own owner may rewrite its marked $policy");
            // Clear: alice may also drop the mark.
            let mut clear = BTreeMap::new();
            clear.insert("$policy".to_string(), serde_json::Value::from(r#"{"read":["public"]}"#.to_string()));
            exec.object_put("ws", &alice(), clear, None).expect("the anchor's own owner may clear its mark");
        }
        crate::tests::test_support::run_cases!(
            governed_creation_blob_create_refuses_ungoverned_under_gate,
            governed_creation_existing_object_write_unaffected,
            adr64_anchor_owner_may_rewrite_and_clear_marked_policy,
        );
    }

    #[test]
    fn adr64_write_admitted_editor_cases() {
        /// (b) A write-admitted non-owner editor may write ordinary data props on the
        /// anchor, but may NOT rewrite or clear its `$policy` — that is now a MANAGE
        /// act gated on the anchor's own owner, not mere `write` membership.
        fn adr64_write_admitted_editor_cannot_rewrite_or_clear_anchor_policy_but_may_write_data() {
            let exec = exec_inherit();
            seed(
                &exec,
                "ws",
                "alice",
                &[("$policy", &policy_json(true, &["owner", "sub:bob"], &["owner", "sub:bob"], &["owner"]))],
            );
            // bob (write-admitted, not the owner) writes an ordinary data property — OK.
            let mut data = BTreeMap::new();
            data.insert("title".to_string(), serde_json::Value::from("workspace".to_string()));
            exec.object_put("ws", &bob(), data, None)
                .expect("a write-admitted editor may still write ordinary data properties");
            // bob attempts to rewrite $policy (still marked, different grant matrix).
            let mut rewrite = BTreeMap::new();
            rewrite.insert(
                "$policy".to_string(),
                serde_json::Value::from(policy_json(true, &["sub:bob"], &["sub:bob"], &["sub:bob"])),
            );
            match exec.object_put("ws", &bob(), rewrite, None) {
                Err(InvokeError::Forbidden(_)) => {}
                other => panic!(
                    "a write-admitted non-owner must be Forbidden from rewriting the anchor's own $policy, got {other:?}"
                ),
            }
            // bob attempts to clear it — also denied.
            let mut clear = BTreeMap::new();
            clear.insert("$policy".to_string(), serde_json::Value::from(r#"{"read":["public"]}"#.to_string()));
            match exec.object_put("ws", &bob(), clear, None) {
                Err(InvokeError::Forbidden(_)) => {}
                other => panic!(
                    "a write-admitted non-owner must be Forbidden from clearing the anchor's own $policy, got {other:?}"
                ),
            }
        }
        /// (c) A write-admitted non-owner editor may not UN-MARK the anchor either
        /// (write `$policy` without `inherit`) — the gate keys on the CURRENT stored
        /// record, not whatever the incoming payload claims.
        fn adr64_write_admitted_editor_cannot_unmark_the_anchor() {
            let exec = exec_inherit();
            seed(
                &exec,
                "ws",
                "alice",
                &[("$policy", &policy_json(true, &["owner", "sub:bob"], &["owner", "sub:bob"], &["owner"]))],
            );
            let mut unmark = BTreeMap::new();
            unmark.insert(
                "$policy".to_string(),
                serde_json::Value::from(policy_json(false, &["sub:bob"], &["sub:bob"], &["sub:bob"])),
            );
            match exec.object_put("ws", &bob(), unmark, None) {
                Err(InvokeError::Forbidden(_)) => {}
                other => panic!("un-marking the anchor must also be denied to a non-owner editor, got {other:?}"),
            }
        }
        /// (d) A first write creating a brand-new, previously-unowned object with an
        /// incoming marked `$policy` is unaffected — first-writer-owns proceeds exactly
        /// as before this ADR (there is no CURRENT record to manage-gate against yet).
        fn adr64_first_writer_create_with_marked_policy_unaffected() {
            let exec = exec_inherit();
            let mut create = BTreeMap::new();
            create.insert(
                "$policy".to_string(),
                serde_json::Value::from(policy_json(true, &["owner"], &["owner"], &["owner"])),
            );
            exec.object_put("ws2", &bob(), create, None)
                .expect("first-writer-owns still admits creating a marked anchor from scratch");
            assert_eq!(exec.object_owner("ws2").unwrap().as_deref(), Some("bob"));
        }
        crate::tests::test_support::run_cases!(
            adr64_write_admitted_editor_cannot_rewrite_or_clear_anchor_policy_but_may_write_data,
            adr64_write_admitted_editor_cannot_unmark_the_anchor,
            adr64_first_writer_create_with_marked_policy_unaffected,
        );
    }

    #[test]
    fn adr64_unmarked_record_rewrite_cases() {
        /// (e) An UNMARKED stored `$policy` is rewritten by its owner only: a write-admitted
        /// member may write the data members but not the policy.
        fn adr64_unmarked_record_rewrite_is_the_owners_alone() {
            let exec = exec_inherit();
            seed(
                &exec,
                "plain",
                "alice",
                &[("$policy", &policy_json(false, &["owner", "sub:bob"], &["owner", "sub:bob"], &["owner"]))],
            );
            let mut rewrite = BTreeMap::new();
            rewrite.insert(
                "$policy".to_string(),
                serde_json::Value::from(policy_json(false, &["public"], &["owner", "sub:bob"], &["owner"])),
            );
            assert!(matches!(exec.object_put("plain", &bob(), rewrite.clone(), None), Err(InvokeError::Forbidden(_))));
            exec.object_put("plain", &alice(), rewrite, None).expect("the owner rewrites its own unmarked policy");
        }
        /// (f) Flag OFF: an editor's rewrite of an (inert, un-live) marked record is
        /// refused like any non-owner's policy write; the owner's is allowed.
        fn adr64_flag_off_editor_rewrite_of_marked_record_is_the_owners_alone() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor"); // inheritance OFF
                                                                        // A marked write is refused with folder rules off, so the stored record is planted.
            let marked = policy_json(true, &["owner", "sub:bob"], &["owner", "sub:bob"], &["owner"]);
            put_protected(&exec, "ws", "alice", &marked, &[]);
            let mut rewrite = BTreeMap::new();
            rewrite.insert(
                "$policy".to_string(),
                serde_json::Value::from(policy_json(false, &["sub:bob"], &["sub:bob"], &["sub:bob"])),
            );
            assert!(matches!(exec.object_put("ws", &bob(), rewrite.clone(), None), Err(InvokeError::Forbidden(_))));
            exec.object_put("ws", &alice(), rewrite, None).expect("the owner may rewrite its record");
        }
        fn un_marking_the_anchor_reverts_the_subtree() {
            let exec = exec_inherit();
            seed(
                &exec,
                "ws",
                "alice",
                &[("$policy", &policy_json(true, &["owner", "sub:carol"], &["owner"], &["owner"]))],
            );
            seed(&exec, "ws/p1", "alice", &[("body", "b")]);
            assert!(exec.object_get("ws/p1", &bob()).is_none(), "governed → hidden");
            assert!(exec.object_get("ws/p1", &carol()).is_some(), "governed → the anchor's readers");
            // Rewrite the anchor's policy WITHOUT the marker (alice, its owner). On the
            // next evaluation the subtree reverts to the default (its owner reads it).
            seed(&exec, "ws", "alice", &[("$policy", &policy_json(false, &["public"], &["owner"], &["owner"]))]);
            assert!(exec.object_get("ws/p1", &bob()).is_none(), "an unmarked list above hands nothing down");
            assert!(exec.object_get("ws/p1", &carol()).is_none(), "no stale governance");
            assert!(exec.object_get("ws/p1", &alice()).is_some(), "its owner reads it");
        }
        crate::tests::test_support::run_cases!(
            adr64_unmarked_record_rewrite_is_the_owners_alone,
            adr64_flag_off_editor_rewrite_of_marked_record_is_the_owners_alone,
            un_marking_the_anchor_reverts_the_subtree,
        );
    }

    #[test]
    fn effective_policy_reports_source_cases() {
        fn effective_policy_reports_source() {
            let exec = exec_inherit();
            seed(&exec, "ws", "alice", &[("$policy", &policy_json(true, &["owner"], &["owner"], &["owner"]))]);
            seed(&exec, "ws/p1", "alice", &[("body", "b")]);
            seed(&exec, "ws/self", "alice", &[("$policy", &policy_json(false, &["public"], &["owner"], &["owner"]))]);
            seed(&exec, "solo", "alice", &[("body", "b")]);
            let p1 = exec.ctx.store.get_attrs("ws/p1").unwrap();
            assert_eq!(
                exec.ctx.effective_object_policy("ws/p1", &p1).source,
                PolicySource::Inherited("ws".to_string())
            );
            let sp = exec.ctx.store.get_attrs("ws/self").unwrap();
            assert_eq!(exec.ctx.effective_object_policy("ws/self", &sp).source, PolicySource::SelfPolicy);
            let solo = exec.ctx.store.get_attrs("solo").unwrap();
            assert_eq!(exec.ctx.effective_object_policy("solo", &solo).source, PolicySource::Default);
        }
        /// Interaction seam: the ADR-0061 verb-tier CAS (`set-at-if`) and ADR-0062
        /// tree governance compose in ONE lock discipline (`write_object_props_held`:
        /// precondition first, then creation gate, then the effective-policy write
        /// gate). A `set-at-if` therefore does NOT bypass governance — a create-if-
        /// absent under a marked anchor is still creation-gated, and a CAS on a
        /// governed existing object still obeys the INHERITED write policy. Pins the
        /// exact place the two features meet.
        fn set_at_if_under_a_governed_tree_respects_governance() {
            let exec = exec_inherit();
            // Anchor: alice owns it; bob is an admitted editor (read+write); carol may
            // READ the tree but not write (so a write denial is an honest Forbidden,
            // not read-oracle-masked NotFound, and the CAS precondition can still see
            // the committed value).
            seed(
                &exec,
                "ws",
                "alice",
                &[(
                    "$policy",
                    &policy_json(true, &["owner", "sub:carol", "sub:bob"], &["owner", "sub:bob"], &["owner"]),
                )],
            );
            let carol = Principal { subject: Some("carol".into()), ..Default::default() };

            // --- Leg 1: create-if-absent (`expected = None`) is creation-gated. ---
            // The CAS precondition passes (property absent), then the creation gate
            // denies read-only carol; carol may read the tree → honest Forbidden, and
            // nothing is created.
            let err = exec.ctx.object_set_at_if("ws/new", "items", "[\"sneak\"]".into(), None, &carol, 0).unwrap_err();
            assert!(
                matches!(err, InvokeError::Forbidden(_)),
                "read-only carol's create-if-absent under a governed tree is creation-gated (Forbidden), got {err:?}"
            );
            assert!(exec.object_owner("ws/new").unwrap().is_none(), "the denied CAS created nothing");

            // The admitted editor bob's create-if-absent passes the same gate, becomes
            // the object's own owner, and commits the value.
            exec.ctx
                .object_set_at_if("ws/new", "items", "[\"a\"]".into(), None, &bob(), 0)
                .expect("admitted editor bob may create-if-absent under the governed tree");
            assert_eq!(exec.object_owner("ws/new").unwrap().as_deref(), Some("bob"), "creator owns it");
            assert_eq!(
                exec.ctx.object_get_at("ws/new", "items", &bob()).as_ref().and_then(|v| v.as_str()),
                Some("[\"a\"]")
            );

            // --- Leg 2: CAS on a governed EXISTING object obeys inherited write policy. ---
            // Read-only carol supplies a MATCHING expected (she can read the value via
            // inherited read), so the precondition passes — yet the inherited write
            // policy still denies her, and the value is untouched.
            let err = exec
                .ctx
                .object_set_at_if("ws/new", "items", "[\"a\",\"hijack\"]".into(), Some("[\"a\"]".into()), &carol, 0)
                .unwrap_err();
            assert!(
                matches!(err, InvokeError::Forbidden(_)),
                "carol's matching-CAS on a governed object is still write-denied by the inherited policy, got {err:?}"
            );
            assert_eq!(
                exec.ctx.object_get_at("ws/new", "items", &bob()).as_ref().and_then(|v| v.as_str()),
                Some("[\"a\"]"),
                "the write-denied CAS left the value untouched"
            );

            // The admitted editor's matching CAS commits (the retry-loop happy path,
            // now proven to run through the same governed gate).
            exec.ctx
                .object_set_at_if("ws/new", "items", "[\"a\",\"b\"]".into(), Some("[\"a\"]".into()), &bob(), 0)
                .expect("admitted editor's matching CAS commits");
            assert_eq!(
                exec.ctx.object_get_at("ws/new", "items", &bob()).as_ref().and_then(|v| v.as_str()),
                Some("[\"a\",\"b\"]")
            );
        }
        fn object_directly_readable_matches_a_direct_get() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            // No `$policy`: readable by its owner alone.
            let mut own_attrs = BTreeMap::new();
            own_attrs.insert("k".to_string(), serde_json::Value::from("v".to_string()));
            exec.object_put("own/1", &alice(), own_attrs, None).expect("put");
            assert!(exec.ctx.object_directly_readable("own/1", &alice()));
            assert!(!exec.ctx.object_directly_readable("own/1", &bob()));

            // Public object: readable by anyone.
            put_protected(&exec, "pub/1", "alice", r#"{"read":["public"]}"#, &[("k", "v")]);
            assert!(exec.ctx.object_directly_readable("pub/1", &bob()));

            // Owner-only object: readable by its owner, not by a stranger.
            put_protected(&exec, "sec/1", "alice", r#"{"read":["sub:alice"]}"#, &[("k", "v")]);
            assert!(exec.ctx.object_directly_readable("sec/1", &alice()));
            assert!(!exec.ctx.object_directly_readable("sec/1", &bob()));

            // A never-created path is not readable by anyone (existence, not just ACL).
            assert!(!exec.ctx.object_directly_readable("never/created", &alice()));

            // An unaddressable (`@`/`$`-reserved) path is never directly readable.
            assert!(!exec.ctx.object_directly_readable("@shared/x", &alice()));
        }
        crate::tests::test_support::run_cases!(
            effective_policy_reports_source,
            set_at_if_under_a_governed_tree_respects_governance,
            object_directly_readable_matches_a_direct_get,
        );
    }

    // ---- ADR-0083 half 2: the `onDelete` read-gate pin --

    fn carol() -> Principal {
        Principal { subject: Some("carol".into()), ..Default::default() }
    }

    // ---- ADR-0159: the pre-delete read set --

    use crate::policy::{PreDeleteRead, ReadAtom};

    fn exec_on(store: Arc<dyn VerbStore>) -> WasmtimeExecutor {
        let mut exec = WasmtimeExecutor::new(store).expect("executor");
        exec.set_policy_inheritance(true);
        exec
    }

    /// The Mem store and a filesystem store, so a set is proven the same on both.
    fn mem_and_fs() -> Vec<(&'static str, Arc<dyn VerbStore>, Option<tempfile::TempDir>)> {
        let dir = tempfile::tempdir().expect("tempdir");
        let fs: Arc<dyn VerbStore> = Arc::new(crate::store::FsStore::open(dir.path()).expect("FsStore"));
        vec![("mem", Arc::new(MemStore::new()), None), ("fs", fs, Some(dir))]
    }

    fn put_raw(exec: &WasmtimeExecutor, path: &str, attrs: &[(&str, serde_json::Value)]) {
        let m: crate::store::Attrs = attrs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
        exec.ctx.store.put_attrs(path, &m).expect("seed");
    }

    fn sub(v: &str) -> ReadAtom {
        ReadAtom::Sub(v.to_string())
    }

    #[test]
    fn object_capability_reads_cases() {
        /// ADR-0083 half 1: every `object`-capability read surface records onto the live
        /// [`crate::request::RequestContext`] — driven directly at the `ExecCtx` level
        /// (bypassing wasm/native dispatch) so this test is fast and exercises each
        /// method in isolation. HTTP-level coverage (content-type gating, the
        /// disclosure filter, and the bounds/overflow behavior) lives in
        /// `http_tests.rs`'s `read_set_*` tests.
        fn object_capability_reads_are_observed_when_a_request_context_is_live() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            let mut attrs = BTreeMap::new();
            attrs.insert("k".to_string(), serde_json::Value::from("v".to_string()));
            exec.object_put("things/a", &alice(), attrs.clone(), None).expect("put");
            exec.object_put("things/b", &alice(), attrs, None).expect("put");

            // No live request context: every read is a no-op for the collector (and
            // must not panic reaching for one).
            assert!(crate::request::current().is_none());
            let _ = exec.ctx.object_get_at("things/a", "k", &alice());

            // Inside `with_request`, each capability surface records its path.
            let reqctx = Arc::new(crate::request::RequestContext::new("GET", Vec::new()));
            crate::request::with_request(reqctx.clone(), || {
                let _ = exec.ctx.object_get_at("things/a", "k", &alice());
                let _ = exec.ctx.object_get_blob_checked("things/b", &alice()).unwrap(); // absent (no `$blob`); still observed
                let _ = exec.ctx.object_shape("things/a", &alice());
                let _ = exec.ctx.buffered_prop_read(
                    "things/a",
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    "things/{id}:probe",
                    &alice(),
                    "k",
                    false,
                );
            });
            let (paths, capped) = reqctx.read_paths();
            assert!(!capped);
            assert_eq!(
                paths,
                vec!["things/a".to_string(), "things/b".to_string()],
                "get-at, get-bytes, shape, and the bound buffered get all recorded, deduplicated: {paths:?}"
            );
        }
        /// The real, end-to-end proof (as opposed to `http_tests.rs`'s hand-built events, needed only because
        /// that harness's `AppState.event_bus` is separate from the executor's own): a real `object_delete`, on
        /// an object carrying its OWN `$policy` (admitting bob, tighter than the anchor's public grant), puts
        /// the read set that policy resolves to on the `onDelete` event of the SAME executor's bus. The set
        /// admits bob and not carol, the way a live read of the object would have an instant earlier.
        fn object_delete_threads_the_pre_delete_read_set_into_the_published_ondelete_event() {
            for (store_name, store, _dir) in mem_and_fs() {
                let exec = exec_on(store);
                seed(&exec, "ws", "alice", &[("$policy", &policy_json(true, &["public"], &["owner"], &["owner"]))]);
                let mut note_attrs = BTreeMap::new();
                note_attrs.insert("body".to_string(), serde_json::Value::from("hi".to_string()));
                note_attrs.insert(
                    "$policy".to_string(),
                    serde_json::Value::from(policy_json(false, &["owner", "sub:bob"], &["owner"], &["owner"])),
                );
                exec.object_put("ws/note", &alice(), note_attrs, None).expect("put");
                assert!(exec.ctx.object_directly_readable("ws/note", &bob()), "[{store_name}] sanity");
                assert!(!exec.ctx.object_directly_readable("ws/note", &carol()), "[{store_name}] sanity");

                let mut subtree_rx = exec.event_bus().subscribe_subtree("ws");
                let mut tap = exec.event_bus().tap_subscribe();
                exec.object_delete("ws/note", &alice(), crate::wasm_exec::CascadeMode::None, None)
                    .expect("owner may delete");

                let delivered = subtree_rx.try_recv().expect("the onDelete reached the subtree channel");
                assert_eq!((delivered.name.as_str(), delivered.topic.as_str()), ("onDelete", "ws/note"));
                let set = delivered.pre_delete_read.as_deref().unwrap_or_else(|| {
                    panic!("[{store_name}] object_delete must put the read set on the onDelete event")
                });
                assert_eq!(
                    *set,
                    PreDeleteRead::from_atoms(vec![sub("alice"), sub("bob")]),
                    "[{store_name}] the object's OWN read list"
                );
                assert!(set.admits(&bob()), "[{store_name}] bob could read it an instant earlier");
                assert!(
                    !set.admits(&carol()),
                    "[{store_name}] carol never could: own policy beats the anchor's public grant"
                );
                assert!(!set.admits(&Principal::anonymous()), "[{store_name}]");
                let on_tap = tap.try_recv().expect("tap");
                assert!(
                    on_tap.pre_delete_read.is_some(),
                    "[{store_name}] the global tap (the subscription loop's feed) carries it too"
                );
                assert!(
                    !exec.ctx.object_directly_readable("ws/note", &bob()),
                    "[{store_name}] the object is gone: a live read denies even bob"
                );
            }
        }
        /// A policy-less child: the set is the governing anchor's read list as it stood at the delete.
        fn object_delete_read_set_comes_from_the_anchor_when_the_child_has_no_own_policy() {
            for (store_name, store, _dir) in mem_and_fs() {
                let exec = exec_on(store);
                seed(
                    &exec,
                    "ws2",
                    "alice",
                    &[("$policy", &policy_json(true, &["owner", "sub:bob"], &["owner"], &["owner"]))],
                );
                let mut attrs = BTreeMap::new();
                attrs.insert("body".to_string(), serde_json::Value::from("hi".to_string()));
                exec.object_put("ws2/note", &alice(), attrs, None).expect("put");
                let mut subtree_rx = exec.event_bus().subscribe_subtree("ws2");
                exec.object_delete("ws2/note", &alice(), crate::wasm_exec::CascadeMode::None, None)
                    .expect("owner may delete");
                let delivered = subtree_rx.try_recv().expect("onDelete reached the subtree channel");
                let set =
                    delivered.pre_delete_read.as_deref().unwrap_or_else(|| panic!("[{store_name}] a set is carried"));
                assert!(set.admits(&bob()), "[{store_name}] the anchor's grant admits bob");
                assert!(!set.admits(&carol()), "[{store_name}] and denies carol");
            }
        }
        crate::tests::test_support::run_cases!(
            object_capability_reads_are_observed_when_a_request_context_is_live,
            object_delete_threads_the_pre_delete_read_set_into_the_published_ondelete_event,
            object_delete_read_set_comes_from_the_anchor_when_the_child_has_no_own_policy,
        );
    }

    #[test]
    fn the_pre_delete_read_cases() {
        /// The parity rule (ADR-0159 D1): for every principal but the reserved subject, the set admits exactly
        /// what `EffectivePolicy::allows_read` admits; for the reserved subject it is never wider.
        fn the_pre_delete_read_set_admits_exactly_what_allows_read_admits() {
            let with =
                |roles: &[&str], groups: &[&str], scopes: &[&str], claims: &[(&str, &str)], subject: Option<&str>| {
                    Principal {
                        subject: subject.map(String::from),
                        roles: roles.iter().map(|s| s.to_string()).collect(),
                        groups: groups.iter().map(|s| s.to_string()).collect(),
                        scopes: scopes.iter().map(|s| s.to_string()).collect(),
                        claims: claims.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                        ..Default::default()
                    }
                };
            let principals: Vec<(&str, Principal)> = vec![
                ("anonymous", Principal::anonymous()),
                ("alice", alice()),
                ("bob", bob()),
                ("registrant bob", crate::wasm_exec::registrant_principal("bob")),
                ("registrant anonymous", crate::wasm_exec::registrant_principal("anonymous")),
                ("role r", with(&["r"], &[], &[], &[], Some("dana"))),
                ("role other", with(&["x"], &[], &[], &[], Some("dana"))),
                ("group g", with(&[], &["g"], &[], &[], Some("dana"))),
                ("scope s", with(&[], &[], &["s"], &[], Some("dana"))),
                ("claim k=v", with(&[], &[], &[], &[("k", "v")], Some("dana"))),
                ("claim k=w", with(&[], &[], &[], &[("k", "w")], Some("dana"))),
                ("anonymous with role r", with(&["r"], &["g"], &["s"], &[("k", "v")], None)),
                ("reserved subject", with(&["r"], &["g"], &["s"], &[("k", "v")], Some("anonymous"))),
            ];
            let lists: &[&[&str]] = &[
                &[],
                &["public"],
                &["owner"],
                &["sub:bob"],
                &["sub:anonymous"],
                &["role:r"],
                &["group:g"],
                &["scope:s"],
                &["claim:k=v"],
                &["prop:p"],
                &["readers:x"],
                &["bogus:token"],
                &["owner", "sub:bob"],
                &["role:r", "group:g", "sub:alice"],
                &["owner", "prop:p", "scope:s", "claim:k=v"],
                &["public", "owner"],
                &["sub:bob", "sub:bob", "role:r"],
            ];
            let prop_values: Vec<Option<serde_json::Value>> = vec![
                Some(serde_json::json!("bob")),
                Some(serde_json::json!("alice")),
                Some(serde_json::json!(7)),
                None,
                Some(serde_json::json!("anonymous")),
            ];
            let exec = exec_on(Arc::new(MemStore::new()));
            let mut n = 0u32;
            let mut checked = 0u32;
            let mut check = |label: &str, path: &str| {
                let attrs = exec.ctx.store.get_attrs(path).expect("read");
                let eff = exec.ctx.effective_object_policy(path, &attrs);
                assert!(!matches!(eff.source, PolicySource::Unresolvable), "{label}: the fixture resolves");
                let set = eff.pre_delete_read();
                for (who, p) in &principals {
                    let (live, carried) = (eff.allows_read(p), set.admits(p));
                    if p.subject.as_deref() == Some("anonymous") {
                        assert!(
                            !carried || live,
                            "{label}: the set admits the reserved subject where allows_read does not"
                        );
                    } else {
                        assert_eq!(carried, live, "{label}: set vs allows_read for {who} (set {set:?})");
                    }
                    checked += 1;
                }
            };
            for list in lists {
                for owner in ["alice", "anonymous"] {
                    for pv in &prop_values {
                        n += 1;
                        let own_pol = policy_json(false, list, &["owner"], &["owner"]);
                        let mut own: Vec<(&str, serde_json::Value)> =
                            vec![("$owner", serde_json::json!(owner)), ("$policy", serde_json::json!(own_pol))];
                        if let Some(v) = pv {
                            own.push(("p", v.clone()));
                        }
                        put_raw(&exec, &format!("par/own{n}"), &own);
                        check(&format!("own {list:?} owner={owner} p={pv:?}"), &format!("par/own{n}"));

                        // Inherited: the owner and `p` come from the ANCHOR, not from the child's own attrs.
                        let anc_pol = policy_json(true, list, &["owner"], &["owner"]);
                        let mut anc: Vec<(&str, serde_json::Value)> =
                            vec![("$owner", serde_json::json!(owner)), ("$policy", serde_json::json!(anc_pol))];
                        if let Some(v) = pv {
                            anc.push(("p", v.clone()));
                        }
                        put_raw(&exec, &format!("par/anc{n}"), &anc);
                        put_raw(
                            &exec,
                            &format!("par/anc{n}/c"),
                            &[("$owner", serde_json::json!("zed")), ("p", serde_json::json!("carol"))],
                        );
                        check(&format!("inherited {list:?} owner={owner} p={pv:?}"), &format!("par/anc{n}/c"));
                    }
                }
            }
            // The default policy (no own `$policy`, no anchor).
            put_raw(&exec, "dflt/x", &[("$owner", serde_json::json!("alice"))]);
            check("default", "dflt/x");
            // 17 lists x 2 owners x 5 values x (own, inherited) + 1 default = 341 policies, each against 13 principals.
            assert_eq!(checked, 4433, "the table ran every cell");
            let default_set = {
                let attrs = exec.ctx.store.get_attrs("dflt/x").unwrap();
                exec.ctx.effective_object_policy("dflt/x", &attrs).pre_delete_read()
            };
            assert_eq!(
                default_set.atoms(),
                [ReadAtom::Sub("alice".into())],
                "the default policy's set names its owner"
            );
        }
        /// Dedup and the `Everyone` collapse reach the set a policy produces.
        fn the_pre_delete_read_set_of_a_policy_is_deduplicated_and_collapses_on_public() {
            let exec = exec_on(Arc::new(MemStore::new()));
            let set_of = |path: &str, read: &[&str]| {
                put_raw(
                    &exec,
                    path,
                    &[
                        ("$owner", serde_json::json!("alice")),
                        ("$policy", serde_json::json!(policy_json(false, read, &["owner"], &["owner"]))),
                    ],
                );
                let attrs = exec.ctx.store.get_attrs(path).unwrap();
                exec.ctx.effective_object_policy(path, &attrs).pre_delete_read()
            };
            assert_eq!(
                set_of("dd/a", &["sub:bob", "owner", "sub:bob", "sub:alice"]).atoms().len(),
                2,
                "alice and bob once each"
            );
            assert_eq!(set_of("dd/b", &["sub:bob", "public", "role:r"]).atoms(), [ReadAtom::Everyone]);
        }
        /// An unresolvable governing policy refuses the delete before any set exists, and publishes nothing.
        fn an_unresolvable_policy_refuses_the_delete_and_publishes_no_ondelete() {
            let exec = exec_on(Arc::new(MemStore::new()));
            put_raw(
                &exec,
                "bad/o",
                &[("$owner", serde_json::json!("alice")), ("$policy", serde_json::json!("{not json"))],
            );
            let attrs = exec.ctx.store.get_attrs("bad/o").unwrap();
            assert!(matches!(exec.ctx.effective_object_policy("bad/o", &attrs).source, PolicySource::Unresolvable));
            let mut subtree_rx = exec.event_bus().subscribe_subtree("bad");
            let e =
                exec.object_delete("bad/o", &alice(), crate::wasm_exec::CascadeMode::None, None).expect_err("refused");
            assert!(matches!(e, InvokeError::Unavailable(_)), "{e:?}");
            assert!(subtree_rx.try_recv().is_err(), "a refused delete publishes nothing");
        }
        crate::tests::test_support::run_cases!(
            the_pre_delete_read_set_admits_exactly_what_allows_read_admits,
            the_pre_delete_read_set_of_a_policy_is_deduplicated_and_collapses_on_public,
            an_unresolvable_policy_refuses_the_delete_and_publishes_no_ondelete,
        );
    }

    #[test]
    fn an_ondelete_is_decided_cases() {
        /// ADR-0159 D1/D4: the read set is fixed under the delete lock. An anchor widened, narrowed or deleted
        /// afterwards neither admits a principal who could not read the object at the delete nor withholds
        /// from one who could, and the gate that decides it reads no store.
        fn an_ondelete_is_decided_by_the_policy_at_the_delete_not_by_the_anchor_after_it() {
            use crate::registrations::event_read_gate;
            for (store_name, store, _dir) in mem_and_fs() {
                let exec = exec_on(store);
                let open = policy_json(true, &["owner", "sub:bob"], &["owner"], &["owner"]);
                let public = policy_json(true, &["public"], &["owner"], &["owner"]);
                let shut = policy_json(true, &["owner"], &["owner"], &["owner"]);
                seed(&exec, "alice/ws", "alice", &[("$policy", &open)]);
                for child in ["widen", "narrow", "gone"] {
                    put_raw(
                        &exec,
                        &format!("alice/ws/{child}"),
                        &[("$owner", serde_json::json!("alice")), ("v", serde_json::json!("1"))],
                    );
                }
                let mut tap = exec.event_bus().tap_subscribe();
                let mut ondelete = |child: &str| {
                    exec.object_delete(
                        &format!("alice/ws/{child}"),
                        &alice(),
                        crate::wasm_exec::CascadeMode::None,
                        None,
                    )
                    .expect("delete");
                    loop {
                        let ev =
                            tap.try_recv().unwrap_or_else(|e| panic!("[{store_name}] no onDelete for {child}: {e:?}"));
                        if ev.name == "onDelete" && ev.topic == format!("alice/ws/{child}") {
                            return ev;
                        }
                    }
                };
                let (ev_widen, ev_narrow, ev_gone) = (ondelete("widen"), ondelete("narrow"), ondelete("gone"));
                let gate = |ev: &crate::events::Event, p: &Principal| event_read_gate(&exec, ev, p);

                // The anchor is widened to public after the delete: carol still could not read it.
                seed(&exec, "alice/ws", "alice", &[("$policy", &public)]);
                assert_eq!(
                    gate(&ev_widen, &carol()),
                    Err("not-readable"),
                    "[{store_name}] a later widening must not admit carol"
                );
                assert_eq!(gate(&ev_widen, &bob()), Ok(()), "[{store_name}] bob was admitted at the delete");
                // The anchor is narrowed to owner-only: bob could read it at the delete.
                seed(&exec, "alice/ws", "alice", &[("$policy", &shut)]);
                assert_eq!(
                    gate(&ev_narrow, &bob()),
                    Ok(()),
                    "[{store_name}] a later narrowing must not withhold from bob"
                );
                assert_eq!(gate(&ev_narrow, &carol()), Err("not-readable"), "[{store_name}]");
                // The anchor is deleted: no live policy remains for the walk to find, and the default is public.
                exec.ctx.store.delete_attrs("alice/ws").expect("delete anchor");
                assert_eq!(
                    gate(&ev_gone, &carol()),
                    Err("not-readable"),
                    "[{store_name}] a deleted anchor must not turn into the public default"
                );
                assert_eq!(gate(&ev_gone, &bob()), Ok(()), "[{store_name}]");
            }
        }
        /// The gate over a carried set reads no store (ADR-0159 D4): every read of the topic and its ancestors
        /// fails, and the verdicts still come back, with no read attempted.
        fn the_ondelete_gate_decides_from_the_set_without_a_store_read() {
            use crate::policy::ReadAtom::Sub;
            let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
            let store: Arc<dyn VerbStore> = fs.clone();
            let exec = exec_on(store);
            for path in ["room", "room/x"] {
                fs.fail_get_attrs(path);
            }
            let ev = |set: Option<PreDeleteRead>| crate::events::Event {
                seq: 7,
                topic: "room/x".into(),
                name: "onDelete".into(),
                data: "{}".into(),
                pre_delete_read: set.map(Arc::new),
                floor_gap: false,
                trimmed_to: 0,
            };
            let gate = |e: &crate::events::Event, p: &Principal| crate::registrations::event_read_gate(&exec, e, p);
            assert_eq!(
                gate(&ev(None), &bob()),
                Err("no-pre-delete-snapshot"),
                "no set: withheld, named as ADR-0110 D3 fixed it"
            );
            assert_eq!(
                gate(&ev(Some(PreDeleteRead::deny_all())), &bob()),
                Err("not-readable"),
                "the empty set admits no one"
            );
            let admits_bob = PreDeleteRead::from_atoms(vec![Sub("bob".into())]);
            assert_eq!(gate(&ev(Some(admits_bob.clone())), &bob()), Ok(()), "an admitting set admits");
            assert_eq!(gate(&ev(Some(admits_bob)), &carol()), Err("not-readable"), "and only its own");
            assert_eq!(fs.injected(), 0, "the gate attempted no store read");
        }
        /// ADR-0159 D1 (contents): the set holds matcher names and subjects, never the object's content.
        fn the_read_set_carries_no_object_content() {
            let exec = exec_on(Arc::new(MemStore::new()));
            let mut attrs = BTreeMap::new();
            attrs.insert("secretprop".to_string(), serde_json::Value::from("secretvalue".to_string()));
            attrs.insert(
                "$policy".to_string(),
                serde_json::Value::from(policy_json(false, &["owner"], &["owner"], &["owner"])),
            );
            exec.object_put("vault/one", &alice(), attrs, None).expect("put");
            let mut rx = exec.event_bus().subscribe_subtree("vault");
            exec.object_delete("vault/one", &alice(), crate::wasm_exec::CascadeMode::None, None).expect("delete");
            let ev = rx.try_recv().expect("onDelete");
            let set = ev.pre_delete_read.as_deref().expect("a set is carried");
            assert_eq!(set.atoms(), [sub("alice")], "only the owner the policy names");
            let encoded = set.encode();
            assert!(
                !encoded.contains("secretvalue") && !encoded.contains("secretprop"),
                "no content in the encoding: {encoded}"
            );
            assert!(!ev.data.contains("secretvalue"), "nor in the event data: {}", ev.data);
        }
        crate::tests::test_support::run_cases!(
            an_ondelete_is_decided_by_the_policy_at_the_delete_not_by_the_anchor_after_it,
            the_ondelete_gate_decides_from_the_set_without_a_store_read,
            the_read_set_carries_no_object_content,
        );
    }

    /// An event transport that records, for each publish, whether the object at `topic` still existed in the
    /// store at that instant, and can be told to fail (seq 0, the PostgreSQL transport's failure signal).
    struct BoundaryProbe {
        store: Arc<MemStore>,
        seen: std::sync::Mutex<Vec<(String, bool)>>,
        fail_ondelete: bool,
    }
    impl crate::events::EventTransport for BoundaryProbe {
        fn deleted_since(&self, _topics: &[String], _mark: u64) -> Option<Vec<String>> {
            Some(Vec::new())
        }
        fn deleted_after(&self, _topic: &str, _seq: u64) -> bool {
            false
        }
        fn publish(&self, topic: &str, name: &str, _data: &str, _read: Option<&crate::policy::PreDeleteRead>) -> u64 {
            let existed = !crate::store::Store::get_attrs(&*self.store, topic).expect("probe read").is_empty();
            let mut seen = self.seen.lock().unwrap();
            seen.push((name.to_string(), existed));
            if self.fail_ondelete && name == "onDelete" {
                return 0;
            }
            seen.len() as u64
        }
        fn replay(&self, _t: &str, _a: u64, _e: usize, _b: usize) -> (Vec<crate::events::Event>, bool) {
            (Vec::new(), false)
        }
        fn replay_mark(&self) -> Option<(String, u64)> {
            Some(("test".to_string(), 0))
        }
    }

    fn probed_exec(fail_ondelete: bool) -> (WasmtimeExecutor, Arc<MemStore>, Arc<BoundaryProbe>) {
        let mem = Arc::new(MemStore::new());
        let store: Arc<dyn VerbStore> = mem.clone();
        let exec = WasmtimeExecutor::new(store).expect("executor");
        let probe = Arc::new(BoundaryProbe { store: mem.clone(), seen: Default::default(), fail_ondelete });
        exec.event_bus().set_transport(probe.clone());
        (exec, mem, probe)
    }

    use crate::tests::test_support::OrderProbe;

    /// An executor wired to an [`OrderProbe`] whose racing delete is `delete(exec)`. Not armed until [`arm`].
    fn order_probe(
        exec: WasmtimeExecutor,
        delete: impl Fn(&WasmtimeExecutor) + Send + Sync + 'static,
    ) -> (Arc<WasmtimeExecutor>, Arc<OrderProbe>) {
        let exec = Arc::new(exec);
        let probe = Arc::new(OrderProbe {
            armed: Default::default(),
            delete: Default::default(),
            order: Default::default(),
            deleter: Default::default(),
        });
        let e = exec.clone();
        assert!(probe.delete.set(Arc::new(move || delete(&e))).is_ok());
        exec.event_bus().set_transport(probe.clone());
        (exec, probe)
    }

    /// Drop the seeding events and arm the probe for the write under test.
    fn arm(probe: &OrderProbe) {
        probe.order.lock().unwrap().clear();
        probe.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Join the racing delete and assert the write event was recorded before the `onDelete`: a write whose event
    /// is published after its lock is released can land after a delete's boundary (restact#1020).
    fn assert_write_event_precedes_delete(probe: &OrderProbe, write_event: &str) {
        let h = probe.deleter.lock().unwrap().take().expect("the intercept fired: the probe started the racing delete");
        h.join().expect("the racing delete thread");
        let order = probe.order.lock().unwrap().clone();
        assert_eq!(
            order,
            [write_event, "onDelete"],
            "a write event must be on the bus before a racing delete's boundary"
        );
    }

    fn plain_delete(path: &'static str) -> impl Fn(&WasmtimeExecutor) + Send + Sync + 'static {
        move |e| {
            let _ = e.object_delete(path, &alice(), crate::wasm_exec::CascadeMode::None, None);
        }
    }

    fn one_attr() -> crate::store::Attrs {
        BTreeMap::from([("k".to_string(), serde_json::Value::from("v".to_string()))])
    }

    #[test]
    fn a_read_set_cases() {
        /// ADR-0159 D1 (cap): a set that would push the event past the per-event data cap becomes the empty
        /// set. The delete still succeeds, nobody is admitted, and one warn names the path and no matcher.
        fn a_read_set_over_the_event_cap_is_empty_and_the_delete_still_succeeds() {
            use crate::telemetry::test_capture::CaptureLayer;
            use tracing_subscriber::layer::SubscriberExt;
            let exec = exec_on(Arc::new(MemStore::new()));
            let huge = "v".repeat(crate::events::max_event_data_bytes() + 1024);
            put_raw(
                &exec,
                "big/o",
                &[
                    ("$owner", serde_json::json!("alice")),
                    ("$policy", serde_json::json!(policy_json(false, &["owner", "prop:p"], &["owner"], &["owner"]))),
                    ("p", serde_json::json!(huge)),
                ],
            );
            let mut rx = exec.event_bus().subscribe_subtree("big");
            let layer = CaptureLayer::new();
            let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
            exec.object_delete("big/o", &alice(), crate::wasm_exec::CascadeMode::None, None)
                .expect("the delete succeeds");
            let ev = rx.try_recv().expect("the onDelete is still published");
            assert_eq!(
                ev.pre_delete_read.as_deref(),
                Some(&PreDeleteRead::deny_all()),
                "an oversized set is replaced by the empty one, not dropped (a missing set reads as no-pre-delete-snapshot)"
            );
            assert!(!ev.pre_delete_read.as_ref().unwrap().admits(&alice()), "nobody is admitted, the owner included");
            let warns: Vec<String> = layer
                .events()
                .into_iter()
                .filter(|e| e.level == "WARN")
                .map(|e| e.fields.values().cloned().collect::<Vec<_>>().join(" "))
                .filter(|l| l.contains("big/o"))
                .collect();
            assert_eq!(warns.len(), 1, "exactly one warn names the object: {warns:?}");
            assert!(
                !warns[0].contains("prop:p") && !warns[0].contains("vvvvvvvv"),
                "no matcher text or value in the line: {warns:?}"
            );
        }
        /// restact#983: the `onDelete` boundary is on the bus BEFORE the store delete (so before the path can be
        /// re-created). Seam: a transport that observes the store at the instant `onDelete` is published; it must still
        /// hold the object, and `onDelete` must be published exactly once.
        fn object_delete_publishes_the_ondelete_boundary_before_the_store_delete() {
            let (exec, _mem, probe) = probed_exec(false);
            let mut attrs = BTreeMap::new();
            attrs.insert("k".to_string(), serde_json::Value::from("v".to_string()));
            exec.object_put("rooms/r1", &alice(), attrs, None).expect("put");
            exec.object_delete("rooms/r1", &alice(), crate::wasm_exec::CascadeMode::None, None).expect("delete");
            let seen = probe.seen.lock().unwrap().clone();
            let deletes: Vec<_> = seen.iter().filter(|(n, _)| n == "onDelete").collect();
            assert_eq!(deletes.len(), 1, "exactly one onDelete per delete: {seen:?}");
            assert!(
                deletes[0].1,
                "the onDelete was published AFTER the object left the store; a re-create could slip in before the boundary: {seen:?}"
            );
        }
        fn issue_1020_data_plane_create_event_precedes_a_racing_delete() {
            let (exec, probe) = order_probe(
                WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor"),
                plain_delete("rooms/r1"),
            );
            arm(&probe);
            exec.object_put("rooms/r1", &alice(), one_attr(), None).expect("create");
            assert_write_event_precedes_delete(&probe, "onCreate");
        }
        crate::tests::test_support::run_cases!(
            a_read_set_over_the_event_cap_is_empty_and_the_delete_still_succeeds,
            object_delete_publishes_the_ondelete_boundary_before_the_store_delete,
            issue_1020_data_plane_create_event_precedes_a_racing_delete,
        );
    }

    #[test]
    fn issue_1020_cases() {
        fn issue_1020_data_plane_update_event_precedes_a_racing_delete() {
            let (exec, probe) = order_probe(
                WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor"),
                plain_delete("rooms/r1"),
            );
            exec.object_put("rooms/r1", &alice(), one_attr(), None).expect("seed");
            arm(&probe);
            let mut next = one_attr();
            next.insert("k".into(), serde_json::Value::from("w".to_string()));
            exec.object_put("rooms/r1", &alice(), next, None).expect("update");
            assert_write_event_precedes_delete(&probe, "onChange");
        }
        fn issue_1020_verb_commit_event_precedes_a_racing_delete() {
            verb_commit_event_precedes_delete(false);
        }
        /// The atomic-invocation commit (ADR-0046, `persist_atomic`).
        fn issue_1020_atomic_commit_event_precedes_a_racing_delete() {
            verb_commit_event_precedes_delete(true);
        }
        crate::tests::test_support::run_cases!(
            issue_1020_data_plane_update_event_precedes_a_racing_delete,
            issue_1020_verb_commit_event_precedes_a_racing_delete,
            issue_1020_atomic_commit_event_precedes_a_racing_delete,
        );
    }

    fn verb_commit_event_precedes_delete(atomic: bool) {
        {
            let mut exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
            exec.set_atomic_invocation(atomic);
            let (exec, probe) = order_probe(exec, plain_delete("m1/1"));
            put_protected(&exec, "m1/1", "alice", r#"{"read":["public"],"write":["public"]}"#, &[]);
            let dv = verb_with("carol", vec![acl_pdef("ip", PropScope::Instance, Subject::Public, Subject::Public)]);
            let mut d = super::load_object_snapshot(&exec.ctx, "m1/1", "m1/1", &dv, &bob());
            d.instance_attrs.insert("ip".into(), "i".into());
            d.wrote_instance.insert("ip".into());
            arm(&probe);
            super::persist_object_data_checked(&exec.ctx, &d, &bob(), exec.ctx.atomic_invocation, None)
                .unwrap_or_else(|e| panic!("[atomic={atomic}] commit: {e:?}"));
            assert_write_event_precedes_delete(&probe, "onChange");
        }
    }

    /// A durable (store-backed) bus over a fault store: the Fs `RESTACT_DURABLE_EVENTS` shape.
    fn durable_exec(events_enabled: bool) -> (WasmtimeExecutor, Arc<crate::tests::fault_store_tests::FaultStore>) {
        let fault = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
        let mut exec = WasmtimeExecutor::new(fault.clone()).expect("executor");
        exec.ctx.event_bus = Arc::new(crate::events::EventBus::with_store(fault.clone()));
        exec.ctx.events_enabled = events_enabled;
        (exec, fault)
    }

    fn recorded_names(exec: &WasmtimeExecutor, path: &str) -> Vec<String> {
        let (replay, _rx) = exec.event_bus().subscribe(path, 0);
        replay.into_iter().map(|e| e.name).collect()
    }

    #[test]
    fn issue_1020_secret_mount_cases() {
        fn issue_1020_secret_seal_event_precedes_a_racing_delete() {
            let (exec, _backend) = exec_secrets();
            let (exec, probe) = order_probe(exec, |e| {
                let _ = e.secret_mount_delete(MOUNT_PATH, &alice(), &crate::Preconditions::default(), false);
            });
            arm(&probe);
            seal_core(&*exec, &alice(), MOUNT_PATH, b"v1").expect("create");
            assert_write_event_precedes_delete(&probe, "onCreate");
        }
        /// restact#983: fail closed. If the boundary cannot be recorded (transport returns seq 0), the delete is
        /// refused as a store fault and the object is untouched. (Not asserted: that no `onDelete` hook fired; the
        /// refusal returns before `on_object_delete`, and a deterministic hook probe needs a deployed guest.)
        fn object_delete_is_refused_and_nothing_is_deleted_when_the_boundary_cannot_be_published() {
            let (exec, mem, _probe) = probed_exec(true);
            let mut attrs = BTreeMap::new();
            attrs.insert("k".to_string(), serde_json::Value::from("v".to_string()));
            exec.object_put("rooms/r1", &alice(), attrs, None).expect("put");
            let r = exec.object_delete("rooms/r1", &alice(), crate::wasm_exec::CascadeMode::None, None);
            assert!(
                matches!(r, Err(InvokeError::Unavailable(_))),
                "a boundary that cannot be recorded refuses the delete: {r:?}"
            );
            assert!(
                !crate::store::Store::get_attrs(&*mem, "rooms/r1").expect("read").is_empty(),
                "the object must still exist after a refused delete"
            );
        }
        /// restact#1020 / ADR-0156 D4: on a durable bus a boundary that cannot be persisted refuses the delete.
        fn issue_1020_durable_bus_delete_is_refused_when_the_boundary_cannot_be_persisted() {
            let (exec, fault) = durable_exec(true);
            exec.object_put("rooms/r1", &alice(), one_attr(), None).expect("put");
            fault.fail_put_attrs("@events/log");
            let r = exec.object_delete("rooms/r1", &alice(), crate::wasm_exec::CascadeMode::None, None);
            assert!(fault.injected() >= 1, "the persist fault must have fired");
            assert!(matches!(r, Err(InvokeError::Unavailable(_))), "{r:?}");
            assert!(
                !crate::store::Store::get_attrs(&*fault, "rooms/r1").expect("read").is_empty(),
                "the object is kept"
            );
        }
        crate::tests::test_support::run_cases!(
            issue_1020_secret_seal_event_precedes_a_racing_delete,
            object_delete_is_refused_and_nothing_is_deleted_when_the_boundary_cannot_be_published,
            issue_1020_durable_bus_delete_is_refused_when_the_boundary_cannot_be_persisted,
        );
    }

    #[test]
    fn issue_1020_disabled_events_with_a_cases() {
        /// restact#1020 / ADR-0156 D3: with events disabled a durable bus still records the deletion boundary.
        fn issue_1020_disabled_events_with_a_durable_bus_still_record_the_ondelete() {
            let (exec, _f) = durable_exec(false);
            exec.object_put("rooms/r1", &alice(), one_attr(), None).expect("put");
            exec.object_delete("rooms/r1", &alice(), crate::wasm_exec::CascadeMode::None, None).expect("delete");
            assert_eq!(
                recorded_names(&exec, "rooms/r1"),
                ["onDelete"],
                "the boundary is recorded under the kill switch"
            );
        }
        /// Same, through a cross-node transport (PostgreSQL's shape).
        fn issue_1020_disabled_events_with_a_transport_still_record_the_ondelete() {
            let (mut exec, _mem, probe) = probed_exec(false);
            exec.ctx.events_enabled = false;
            exec.object_put("rooms/r1", &alice(), one_attr(), None).expect("put");
            exec.object_delete("rooms/r1", &alice(), crate::wasm_exec::CascadeMode::None, None).expect("delete");
            let seen = probe.seen.lock().unwrap().clone();
            assert!(seen.iter().any(|(n, _)| n == "onDelete"), "the boundary reaches the transport: {seen:?}");
        }
        /// Its fail-closed side: a transport that cannot record the boundary refuses the delete even when disabled.
        fn issue_1020_disabled_events_with_a_failing_transport_refuse_the_delete() {
            let (mut exec, mem, _probe) = probed_exec(true);
            exec.ctx.events_enabled = false;
            exec.object_put("rooms/r1", &alice(), one_attr(), None).expect("put");
            let r = exec.object_delete("rooms/r1", &alice(), crate::wasm_exec::CascadeMode::None, None);
            assert!(matches!(r, Err(InvokeError::Unavailable(_))), "{r:?}");
            assert!(!crate::store::Store::get_attrs(&*mem, "rooms/r1").expect("read").is_empty());
        }
        crate::tests::test_support::run_cases!(
            issue_1020_disabled_events_with_a_durable_bus_still_record_the_ondelete,
            issue_1020_disabled_events_with_a_transport_still_record_the_ondelete,
            issue_1020_disabled_events_with_a_failing_transport_refuse_the_delete,
        );
    }

    #[test]
    fn issue_1020_disabled_events_cases() {
        /// Guard (passes today): disabled events and an in-memory bus record nothing; its history cannot outlive a restart.
        fn issue_1020_disabled_events_with_an_in_memory_bus_record_nothing() {
            let mut exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
            exec.ctx.events_enabled = false;
            exec.object_put("rooms/r1", &alice(), one_attr(), None).expect("put");
            exec.object_delete("rooms/r1", &alice(), crate::wasm_exec::CascadeMode::None, None).expect("delete");
            assert!(recorded_names(&exec, "rooms/r1").is_empty());
        }
        /// restact#983: a coupled-mode (cascade) delete whose boundary cannot be recorded removes nothing, so the
        /// verb anchored at the object survives with it.
        fn cascade_delete_keeps_the_anchored_verb_when_the_boundary_cannot_be_published() {
            let (exec, mem, _probe) = probed_exec(true);
            let mut attrs = BTreeMap::new();
            attrs.insert("k".to_string(), serde_json::Value::from("v".to_string()));
            exec.object_put("rooms/r1", &alice(), attrs, None).expect("put");
            let rec: crate::store::DeploymentRecord = serde_json::from_value(serde_json::json!({
                "route": "rooms/r1:v", "kind": "action", "sha256": "0".repeat(64),
                "fuel": 1, "memory_bytes": 1, "wall_clock_ms": 1, "owner": "alice"
            }))
            .expect("record");
            crate::store::Store::put_deployment(&*mem, &rec).expect("anchor a verb at the object");
            let r = exec.object_delete("rooms/r1", &alice(), crate::wasm_exec::CascadeMode::Cascade, None);
            assert!(matches!(r, Err(InvokeError::Unavailable(_))), "{r:?}");
            assert!(
                !crate::store::Store::get_attrs(&*mem, "rooms/r1").expect("read").is_empty(),
                "the object survives the refused cascade"
            );
            assert!(
                crate::store::Store::deployment(&*mem, "rooms/r1:v").expect("read").is_some(),
                "the anchored verb survives the refused cascade"
            );
        }
        /// restact#983: a secrets-mount delete whose boundary cannot be recorded purges nothing: the backend still
        /// holds the value, the reference stays, and the refusal is audited as an event-log fault, not a backend one.
        fn secret_mount_delete_keeps_the_value_when_the_boundary_cannot_be_published() {
            let (exec, backend) = exec_secrets();
            seal_core(&exec, &alice(), MOUNT_PATH, b"v1").expect("create");
            exec.event_bus().set_transport(Arc::new(FailingTransport));
            let r = exec.secret_mount_delete(MOUNT_PATH, &alice(), &crate::Preconditions::default(), false);
            let Err(e) = r else { panic!("the delete must be refused") };
            assert!(matches!(e, InvokeError::Unavailable(_)), "{e:?}");
            assert_eq!(audit_outcome(&e), "event-log-error");
            assert!(backend.versions.lock().unwrap().contains_key(MOUNT_PATH), "the backend still holds the value");
            assert!(!exec.ctx.store.get_attrs(MOUNT_PATH).unwrap().is_empty(), "the reference stays");
        }

        /// The audit label separates a refusal of the caller's request and a denial from a host fault.
        fn audit_outcome_separates_refusals_and_denials_from_faults() {
            let text = || "d".to_string();
            let refused = |code: &str| InvokeError::Refused { code: code.into(), detail: text() };
            let cases = [
                (InvokeError::PreconditionFailed(text()), "refused"),
                (InvokeError::BadRequest(text()), "refused"),
                (InvokeError::BadParameter { parameter: text(), detail: text() }, "refused"),
                (InvokeError::TooLarge(text()), "refused"),
                (InvokeError::PropertyFinal(text()), "refused"),
                (InvokeError::Quota(crate::quota::QuotaHit::objects()), "refused"),
                (InvokeError::BlockedByVerbs { detail: text(), verbs: Vec::new() }, "refused"),
                (refused("conflict"), "refused"),
                (refused("governing-anchor"), "refused"),
                (refused("ancestor-claim"), "refused"),
                (refused(MALFORMED_PRECONDITION), "refused"),
                (refused("unavailable"), "backend-error"),
                (InvokeError::Forbidden(text()), "denied"),
                (InvokeError::Unauthorized, "denied"),
                (InvokeError::NotFound, "not-found"),
                (InvokeError::Unavailable(format!("{}: d", crate::wasm_exec::EVENT_LOG_REFUSAL)), "event-log-error"),
                (InvokeError::Unavailable(text()), "backend-error"),
                (InvokeError::Internal(text()), "error"),
                (InvokeError::Trap(text()), "error"),
                (InvokeError::Busy { detail: text(), retry_after_secs: 1 }, "error"),
                (InvokeError::Timeout, "error"),
                (InvokeError::OutOfFuel, "error"),
            ];
            for (e, want) in cases {
                assert_eq!(audit_outcome(&e), want, "{e:?}");
            }
        }
        crate::tests::test_support::run_cases!(
            issue_1020_disabled_events_with_an_in_memory_bus_record_nothing,
            cascade_delete_keeps_the_anchored_verb_when_the_boundary_cannot_be_published,
            secret_mount_delete_keeps_the_value_when_the_boundary_cannot_be_published,
            audit_outcome_separates_refusals_and_denials_from_faults,
        );
    }

    /// A transport that records nothing (seq 0 for every publish).
    struct FailingTransport;
    impl crate::events::EventTransport for FailingTransport {
        fn deleted_since(&self, _topics: &[String], _mark: u64) -> Option<Vec<String>> {
            Some(Vec::new())
        }
        fn deleted_after(&self, _topic: &str, _seq: u64) -> bool {
            false
        }
        fn publish(&self, _t: &str, _n: &str, _d: &str, _r: Option<&crate::policy::PreDeleteRead>) -> u64 {
            0
        }
        fn replay(&self, _t: &str, _a: u64, _e: usize, _b: usize) -> (Vec<crate::events::Event>, bool) {
            (Vec::new(), false)
        }
        fn replay_mark(&self) -> Option<(String, u64)> {
            Some(("test".to_string(), 0))
        }
    }

    // ---- ADR-0087 D4-D8 (tranche c): the mediated mount ----

    /// A minimal in-memory `SecretsBackend` mock for the mediation tests below —
    /// full control over failure injection (`put`/`delete` can be forced to
    /// error), which the real `FileSecretsBackend` doesn't offer without
    /// corrupting an actual file on disk.
    struct MockBackend {
        // key -> (version, created_at_unix) — `updated_at_unix` is derived as
        // `created_at_unix + version` so it strictly advances on rotation while
        // staying EQUAL to `created_at_unix` at version 1 (birth), matching the
        // real `FileSecretsBackend`'s semantics (`created_at_unix` fixed at
        // first put, `updated_at_unix = now` every put).
        versions: Mutex<HashMap<String, (u64, u64)>>,
        fail: std::sync::atomic::AtomicBool,
        put_calls: std::sync::atomic::AtomicU64,
    }
    impl MockBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                versions: Mutex::new(HashMap::new()),
                fail: std::sync::atomic::AtomicBool::new(false),
                put_calls: std::sync::atomic::AtomicU64::new(0),
            })
        }
        fn set_fail(&self, fail: bool) {
            self.fail.store(fail, std::sync::atomic::Ordering::SeqCst);
        }
        fn put_calls(&self) -> u64 {
            self.put_calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }
    impl crate::secrets::SecretsBackend for MockBackend {
        fn put(&self, key: &str, _value: &[u8]) -> std::io::Result<crate::secrets::SecretMeta> {
            self.put_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(std::io::Error::other("mock backend failure"));
            }
            let mut v = self.versions.lock().unwrap();
            let created_at_unix = v.get(key).map(|&(_, c)| c).unwrap_or(1_700_000_000);
            let version = v.get(key).map(|&(ver, _)| ver + 1).unwrap_or(1);
            v.insert(key.to_string(), (version, created_at_unix));
            Ok(crate::secrets::SecretMeta { version, created_at_unix, updated_at_unix: created_at_unix + version - 1 })
        }
        fn meta(&self, key: &str) -> std::io::Result<Option<crate::secrets::SecretMeta>> {
            Ok(self.versions.lock().unwrap().get(key).map(|&(version, created_at_unix)| crate::secrets::SecretMeta {
                version,
                created_at_unix,
                updated_at_unix: created_at_unix + version - 1,
            }))
        }
        fn delete(&self, key: &str) -> std::io::Result<()> {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(std::io::Error::other("mock backend failure"));
            }
            self.versions.lock().unwrap().remove(key);
            Ok(())
        }
        fn resolve(&self, _key: &str) -> std::io::Result<Option<Zeroizing<Vec<u8>>>> {
            Ok(None)
        }
        fn ping(&self) -> std::io::Result<()> {
            Ok(())
        }
        fn label(&self) -> &'static str {
            "mock (test)"
        }
    }

    /// A host with the secrets mount configured (mount pattern + a fresh
    /// `MockBackend`), inheritance OFF, governed-creation OFF — the plain case.
    fn exec_secrets() -> (WasmtimeExecutor, Arc<MockBackend>) {
        let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
        let mut exec = WasmtimeExecutor::new(store).expect("executor");
        exec.set_secrets_mount_pattern(Some("ws/{ws}/secrets/{name}".to_string()));
        let backend = MockBackend::new();
        exec.set_secrets_backend(backend.clone());
        (exec, backend)
    }

    const MOUNT_PATH: &str = "ws/w1/secrets/stripe-key";
    const SENTINEL: &[u8] = b"sk_live_PLANTED_SENTINEL_never_persisted";

    #[test]
    fn a_verb_tier_create_cases() {
        /// M1: the VERB-TIER half of ADR-0094's creating-write
        /// rule (D1 rule 1). The data-plane half is pinned in `http_tests`;
        /// this is the other entry into the same engine gate — and it matters more,
        /// because a verb can never write `$policy` at all (ADR-0062 R2), so a verb
        /// can never create an object under the declared connector prefix, whether the
        /// create is immediate (`set-at`), a bound `set`, or an atomic commit (the
        /// buffered paths are pinned by the `issue_327_*` tests). That is
        /// the intended reading: connectors are born through the embedder's own
        /// governed creation flow, never conjured by a verb.
        fn a_verb_tier_create_under_the_connector_prefix_is_refused() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let mut exec = WasmtimeExecutor::new(store).expect("executor");
            exec.set_egress_connector_prefix(Some("ws/{ws}/connectors".to_string()));
            let err = exec
                .ctx
                .object_set_at("ws/1/connectors/new", "k", serde_json::json!("v"), &alice(), 0)
                .expect_err("a verb-tier create under the prefix must refuse");
            match &err {
                InvokeError::Refused { code, .. } => {
                    assert_eq!(code, "connector-birth-ungoverned", "{err:?}")
                }
                other => panic!("expected the birth refusal, got {other:?}"),
            }
            // Outside the prefix the same write is ordinary.
            exec.ctx
                .object_set_at("ws/1/plain/new", "k", serde_json::json!("v"), &alice(), 0)
                .expect("an ordinary verb-tier create is untouched");
            // And an UPDATE under the prefix is untouched too: seed the object with
            // its own owner-only policy first, then write a property.
            let governed: crate::store::Attrs = [
                ("$owner".to_string(), "alice".to_string()),
                ("$policy".to_string(), r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#.to_string()),
            ]
            .into_iter()
            .map(|(k, v)| (k, serde_json::Value::from(v)))
            .collect();
            exec.ctx.store.put_attrs("ws/1/connectors/api", &governed).expect("seed");
            exec.ctx
                .object_set_at("ws/1/connectors/api", "k", serde_json::json!("v"), &alice(), 0)
                .expect("an update under the prefix is not a birth");
        }
        /// R1/D1: after a mediated PUT, the stored attrs carry metadata only — no
        /// `value` key, and the sentinel value never appears anywhere in the
        /// object's stored representation (byte-grep, not just key-absence).
        fn secret_seal_never_persists_the_value() {
            let (exec, _backend) = exec_secrets();
            seal_core(&exec, &alice(), MOUNT_PATH, SENTINEL).expect("create");
            let attrs = exec.ctx.store.get_attrs(MOUNT_PATH).unwrap();
            assert!(!attrs.contains_key("value"), "no 'value' key ever lands in storage");
            for (k, v) in &attrs {
                assert!(
                    !v.to_string().as_bytes().windows(SENTINEL.len()).any(|w| w == SENTINEL),
                    "key {k} leaked the sentinel"
                );
                assert_ne!(k, "value");
            }
        }
        /// R1/D6/D5: a creating PUT stamps `version="1"`, `$create_time`/
        /// `$update_time`, and the born-owner-only UNMARKED `$policy` — and
        /// `$owner` becomes the creator (first-writer-owns, "for free" from the
        /// shared write core).
        fn secret_seal_create_stamps_version_timestamps_and_birth_policy() {
            let (exec, _backend) = exec_secrets();
            let created = seal_core(&exec, &alice(), MOUNT_PATH, b"v1").expect("create");
            assert!(created, "first put is a creation");
            let attrs = exec.ctx.store.get_attrs(MOUNT_PATH).unwrap();
            assert_eq!(attrs.str_of("version"), Some("1"));
            assert_eq!(attrs.str_of("$owner"), Some("alice"));
            assert!(attrs.contains_key("$create_time"));
            assert!(attrs.contains_key("$update_time"));
            assert_eq!(attrs.get("$create_time"), attrs.get("$update_time"), "birth: created == updated");
            let rec: crate::store::ObjectPolicyRecord =
                serde_json::from_str(attrs.str_of("$policy").expect("stamped")).unwrap();
            assert_eq!(rec.read, vec!["owner".to_string()]);
            assert_eq!(rec.write, vec!["owner".to_string()]);
            assert_eq!(rec.delete, vec!["owner".to_string()]);
            assert_eq!(rec.inherit, crate::store::Inherit::Off, "D6.4: unmarked");
        }
        crate::tests::test_support::run_cases!(
            a_verb_tier_create_under_the_connector_prefix_is_refused,
            secret_seal_never_persists_the_value,
            secret_seal_create_stamps_version_timestamps_and_birth_policy,
        );
    }

    #[test]
    fn secret_seal_cases() {
        /// R1/D5: a second put ROTATES — version bumps, `$create_time` is
        /// unchanged (birth-only), `$update_time` advances, and `$policy` is
        /// UNTOUCHED (R2/D6.3: post-birth, `$`-members stay off the mediated PUT
        /// path — the mediation never re-stamps on rotation).
        fn secret_seal_rotate_bumps_version_leaves_create_time_and_policy_alone() {
            let (exec, _backend) = exec_secrets();
            seal_core(&exec, &alice(), MOUNT_PATH, b"v1").expect("create");
            let before = exec.ctx.store.get_attrs(MOUNT_PATH).unwrap();
            let rotated = seal_core(&exec, &alice(), MOUNT_PATH, b"v2").expect("rotate");
            assert!(!rotated, "a second put on an existing reference is a rotation, not a creation");
            let after = exec.ctx.store.get_attrs(MOUNT_PATH).unwrap();
            assert_eq!(after.str_of("version"), Some("2"));
            assert_eq!(before.get("$create_time"), after.get("$create_time"), "birth-only");
            assert_eq!(before.get("$policy"), after.get("$policy"), "never re-stamped post-birth");
        }
        /// R3: authorization is the reference's own effective `$policy` — a
        /// stranger may not rotate (write-gated) or read (owner-only from birth).
        fn secret_seal_is_owner_gated_after_birth() {
            let (exec, _backend) = exec_secrets();
            seal_core(&exec, &alice(), MOUNT_PATH, b"v1").expect("create");
            let err = seal_core(&exec, &bob(), MOUNT_PATH, b"v2").unwrap_err();
            assert!(matches!(err, InvokeError::NotFound), "got {err:?}");
            // Metadata (e.g. `version`) is not readable by bob either — born
            // owner-only, no grant issued.
            assert!(exec.object_get(MOUNT_PATH, &bob()).is_none());
            assert!(exec.object_get(MOUNT_PATH, &alice()).is_some());
        }
        crate::tests::test_support::run_cases!(
            secret_seal_rotate_bumps_version_leaves_create_time_and_policy_alone,
            secret_seal_is_owner_gated_after_birth,
        );
    }

    #[test]
    fn secret_seal_refused_write_cases() {
        /// R5: a refused write (unauthorized rotation attempt) never touches the
        /// backend at all — authorization is checked BEFORE any backend I/O.
        fn secret_seal_refused_write_never_calls_the_backend() {
            let (exec, backend) = exec_secrets();
            seal_core(&exec, &alice(), MOUNT_PATH, b"v1").expect("create");
            assert_eq!(backend.put_calls(), 1);
            let _ = seal_core(&exec, &bob(), MOUNT_PATH, b"v2");
            assert_eq!(backend.put_calls(), 1, "the refused rotation must not have reached the backend");
        }
        /// R5: the backend unreachable at runtime → `Unavailable` (mapped to `503`
        /// at the HTTP layer), never a fallback to storing the value — and the
        /// object is left exactly as it was (no partial write).
        fn secret_seal_backend_failure_is_unavailable_and_leaves_no_partial_write() {
            let (exec, backend) = exec_secrets();
            backend.set_fail(true);
            let err = seal_core(&exec, &alice(), MOUNT_PATH, b"v1").unwrap_err();
            assert!(matches!(err, InvokeError::Unavailable(_)), "got {err:?}");
            assert!(exec.ctx.store.get_attrs(MOUNT_PATH).unwrap().is_empty(), "no partial object was created");
        }
        /// D6.1/self-anchoring: gate ON, no marked anchor over the mount — the
        /// mediated creation's OWN `$policy` (injected before `check_creation_gate`
        /// runs) satisfies branch 2, admitted for ANY principal (no anchor to
        /// restrict to).
        fn secret_seal_self_anchors_under_the_governed_creation_gate() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let mut exec = WasmtimeExecutor::new(store).expect("executor");
            exec.set_policy_inheritance(true);
            exec.set_governed_creation(true);
            exec.set_secrets_mount_pattern(Some("ws/{ws}/secrets/{name}".to_string()));
            exec.set_secrets_backend(MockBackend::new());
            seal_core(&exec, &bob(), MOUNT_PATH, b"v1").expect("D6.1: a mediated creation self-anchors under the gate");
            assert_eq!(exec.object_owner(MOUNT_PATH).unwrap().as_deref(), Some("bob"));
        }
        crate::tests::test_support::run_cases!(
            secret_seal_refused_write_never_calls_the_backend,
            secret_seal_backend_failure_is_unavailable_and_leaves_no_partial_write,
            secret_seal_self_anchors_under_the_governed_creation_gate,
        );
    }

    #[test]
    fn secret_seal_under_a_marked_cases() {
        /// D6.2: under a MARKED anchor governing the mount, creating a secret is a
        /// MANAGE act reserved to the ANCHOR's owner — an editor merely admitted to
        /// the anchor's `write` list is refused, even though `check_creation_gate`
        /// alone would have admitted them.
        fn secret_seal_under_a_marked_anchor_is_owner_only_even_for_a_write_admitted_editor() {
            let (mut exec, _backend) = exec_secrets();
            exec.set_policy_inheritance(true);
            // alice owns the workspace anchor; bob is admitted to WRITE (editor) but
            // is NOT the owner.
            seed(
                &exec,
                "ws/w1",
                "alice",
                &[("$policy", &policy_json(true, &["owner", "sub:bob"], &["owner", "sub:bob"], &["owner"]))],
            );
            let err = seal_core(&exec, &bob(), MOUNT_PATH, b"v1").unwrap_err();
            assert!(
                matches!(err, InvokeError::Forbidden(_)),
                "D6.2: an editor admitted to write may not CREATE a secret under a governed workspace, got {err:?}"
            );
            assert!(exec.object_owner(MOUNT_PATH).unwrap().is_none(), "the refused create must not exist");
            // The anchor's OWNER may.
            seal_core(&exec, &alice(), MOUNT_PATH, b"v1").expect("D6.2: the anchor owner may create");
            assert_eq!(exec.object_owner(MOUNT_PATH).unwrap().as_deref(), Some("alice"));
        }
        /// Slots born earlier: a policy-less object with `$owner` (what a
        /// value-less `PUT {}` leaves behind) must be stamped owner-only by
        /// the first mediated `value` write, so the editor's inherited access ends
        /// there. Seeded straight into the store (that state cannot be produced
        /// through the write path).
        fn secret_seal_value_onto_a_policyless_preexisting_slot_stamps_birth_policy() {
            let (mut exec, _backend) = exec_secrets();
            exec.set_policy_inheritance(true);
            seed(
                &exec,
                "ws/w1",
                "alice",
                &[("$policy", &policy_json(true, &["owner", "sub:bob"], &["owner", "sub:bob"], &["owner"]))],
            );
            seed(&exec, MOUNT_PATH, "alice", &[]); // the legacy empty slot: owner, no $policy
            let created = seal_core(&exec, &alice(), MOUNT_PATH, b"v1").expect("owner fills her own slot");
            assert!(!created, "the object already existed: not a creation");
            let attrs = exec.ctx.store.get_attrs(MOUNT_PATH).unwrap();
            let rec: crate::store::ObjectPolicyRecord = serde_json::from_str(
                attrs
                    .str_of("$policy")
                    .expect("rule 2: a value write onto a policy-less slot must stamp the birth policy"),
            )
            .unwrap();
            assert_eq!(rec.read, vec!["owner".to_string()]);
            assert_eq!(rec.write, vec!["owner".to_string()]);
            assert_eq!(rec.inherit, crate::store::Inherit::Off, "unmarked, like every birth policy");
            let err = seal_core(&exec, &bob(), MOUNT_PATH, b"v2").unwrap_err();
            // The refusal is the one the same write gets at an ABSENT slot under the anchor.
            let absent = seal_core(&exec, &bob(), "ws/w1/secrets/r4-absent-sibling", b"v2").unwrap_err();
            assert!(matches!(absent, InvokeError::Forbidden(_)), "absent-slot baseline, got {absent:?}");
            assert!(
                matches!(err, InvokeError::Forbidden(_)),
                "the editor is out after the stamp, answered as at an absent slot, got {err:?}"
            );
        }
        /// Rule 2 is the OWNER's act: a writer who is not the slot's `$owner` is
        /// refused (no stamp, backend untouched), so a planter can never lock the
        /// real owner out of a legacy slot; and the owner's stamping write keeps
        /// `op=rotate` but carries `restamped=true` in its audit line.
        fn secret_seal_rule2_stamp_is_refused_for_a_non_owner_and_audited_restamped_for_the_owner() {
            let lines = capture_audit_lines(|| {
                let (exec, backend) = exec_secrets();
                // A folder that hands public read down, so alice reads the slot and is refused as a non-writer.
                let folder = r#"{"read":["public"],"write":["owner"],"delete":["owner"],"inherit":["read"]}"#;
                let (parent, _) = MOUNT_PATH.rsplit_once('/').expect("nested");
                put_protected(&exec, parent, "bob", folder, &[]);
                seed(&exec, MOUNT_PATH, "bob", &[]); // legacy slot planted by bob
                let err = seal_core(&exec, &alice(), MOUNT_PATH, b"v1").unwrap_err();
                assert!(matches!(err, InvokeError::Forbidden(_)), "got {err:?}");
                assert!(
                    !exec.ctx.store.get_attrs(MOUNT_PATH).unwrap().contains_key("$policy"),
                    "no stamp for a non-owner"
                );
                assert!(backend.versions.lock().unwrap().is_empty(), "backend untouched");
                seal_core(&exec, &bob(), MOUNT_PATH, b"v1").expect("the slot's own owner fills it");
                assert!(exec.ctx.store.get_attrs(MOUNT_PATH).unwrap().contains_key("$policy"));
            });
            let ok: Vec<&String> = lines.iter().filter(|l| l.contains("outcome=ok")).collect();
            assert_eq!(ok.len(), 1, "{lines:?}");
            assert!(ok[0].contains("op=rotate") && ok[0].contains("restamped=true"), "{}", ok[0]);
        }
        crate::tests::test_support::run_cases!(
            secret_seal_under_a_marked_anchor_is_owner_only_even_for_a_write_admitted_editor,
            secret_seal_value_onto_a_policyless_preexisting_slot_stamps_birth_policy,
            secret_seal_rule2_stamp_is_refused_for_a_non_owner_and_audited_restamped_for_the_owner,
        );
    }

    /// Run `f` (which builds its OWN fresh executor) under a scoped capture and
    /// return every `secrets-audit:` line. `CaptureLayer::new()` keeps tracing's
    /// callsite registry in many-dispatcher mode, so no attempt is retried (restact#339).
    fn capture_audit_lines(f: impl Fn()) -> Vec<String> {
        use tracing_subscriber::layer::SubscriberExt;
        let layer = crate::telemetry::test_capture::CaptureLayer::new();
        let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
        tracing::callsite::rebuild_interest_cache();
        f();
        drop(guard);
        layer
            .events()
            .iter()
            .filter_map(|e| e.fields.get("message").cloned())
            .filter(|m| m.starts_with("secrets-audit:"))
            .collect()
    }

    #[test]
    fn secret_seal_value_cases() {
        /// Rule 2 must not clobber an explicit policy a pre-existing slot already
        /// carries (the grant flow): only a POLICY-LESS slot is stamped.
        fn secret_seal_value_keeps_a_preexisting_explicit_policy() {
            let (exec, _backend) = exec_secrets();
            let explicit = policy_json(false, &["owner", "sub:bob"], &["owner"], &["owner"]);
            seed(&exec, MOUNT_PATH, "alice", &[("$policy", &explicit)]);
            seal_core(&exec, &alice(), MOUNT_PATH, b"v1").expect("owner rotates");
            let attrs = exec.ctx.store.get_attrs(MOUNT_PATH).unwrap();
            assert_eq!(attrs.str_of("$policy"), Some(explicit.as_str()), "an explicit policy is never replaced");
        }
        /// Rule 3: the audit line stays honest about birth vs rotate. A value write
        /// onto an existing slot is `op=rotate`; only the creating write is
        /// `op=create`.
        fn secret_seal_audit_op_is_create_for_birth_and_rotate_after() {
            let lines = capture_audit_lines(|| {
                let (exec, _backend) = exec_secrets();
                seal_core(&exec, &alice(), MOUNT_PATH, b"v1").expect("create");
                seal_core(&exec, &alice(), MOUNT_PATH, b"v2").expect("rotate");
            });
            let ops: Vec<String> =
                lines.iter().map(|m| m.split_whitespace().nth(1).unwrap_or("").to_string()).collect();
            assert_eq!(ops, vec!["op=create".to_string(), "op=rotate".to_string()], "{ops:?}");
            assert!(lines.iter().all(|l| !l.contains("restamped")), "no restamp on a birth or a rotation: {lines:?}");
        }
        fn verb_tier_set_at_refuses_value_and_version_on_a_mount_path() {
            let (exec, _backend) = exec_secrets();
            let err = exec.ctx.object_set_at(MOUNT_PATH, "value", serde_json::json!("sneaky"), &alice(), 0);
            assert!(matches!(err, Err(InvokeError::Forbidden(_))), "got {err:?}");
            let err = exec.ctx.object_set_at(MOUNT_PATH, "version", serde_json::json!("99"), &alice(), 0);
            assert!(matches!(err, Err(InvokeError::Forbidden(_))), "got {err:?}");
            // A non-reserved name is unaffected.
            exec.ctx
                .object_set_at(MOUNT_PATH, "notes", serde_json::json!("hi"), &alice(), 0)
                .expect("a non-reserved name on a mount path is an ordinary write");
        }
        crate::tests::test_support::run_cases!(
            secret_seal_value_keeps_a_preexisting_explicit_policy,
            secret_seal_audit_op_is_create_for_birth_and_rotate_after,
            verb_tier_set_at_refuses_value_and_version_on_a_mount_path,
        );
    }

    #[test]
    fn verb_tier_cases() {
        fn verb_tier_set_at_if_refuses_value_and_version_on_a_mount_path() {
            let (exec, _backend) = exec_secrets();
            let err = exec.ctx.object_set_at_if(MOUNT_PATH, "value", serde_json::json!("sneaky"), None, &alice(), 0);
            assert!(matches!(err, Err(InvokeError::Forbidden(_))), "got {err:?}");
            let err = exec.ctx.object_set_at_if(MOUNT_PATH, "version", serde_json::json!("99"), None, &alice(), 0);
            assert!(matches!(err, Err(InvokeError::Forbidden(_))), "got {err:?}");
        }
        fn verb_tier_refusal_is_off_when_no_mount_is_configured() {
            // The default host (no `set_secrets_mount_pattern` call): `value`/
            // `version` are ordinary undeclared property names, byte-identical to
            // before this ADR.
            let exec = exec_inherit();
            exec.object_put("things/1", &alice(), BTreeMap::new(), None).unwrap();
            exec.ctx
                .object_set_at("things/1", "value", serde_json::json!("ordinary"), &alice(), 0)
                .expect("no mount configured: 'value' is just a property name");
            exec.ctx
                .object_set_at("things/1", "version", serde_json::json!("1"), &alice(), 0)
                .expect("no mount configured: 'version' is just a property name");
        }
        fn verb_tier_refusal_requires_the_path_to_actually_match_the_mount() {
            let (exec, _backend) = exec_secrets();
            // A path that does NOT match the configured mount pattern: 'value' is
            // just an ordinary property name there.
            exec.ctx
                .object_set_at("ws/w1/pages/1", "value", serde_json::json!("ordinary"), &alice(), 0)
                .expect("off-mount path: 'value' is unaffected");
        }
        crate::tests::test_support::run_cases!(
            verb_tier_set_at_if_refuses_value_and_version_on_a_mount_path,
            verb_tier_refusal_is_off_when_no_mount_is_configured,
            verb_tier_refusal_requires_the_path_to_actually_match_the_mount,
        );
    }

    // ---- R5: DELETE (purge-before-reference, idempotent purge, oracle-avoidance) ----

    #[test]
    fn secret_mount_delete_cases() {
        fn secret_mount_delete_purges_backend_then_removes_the_reference() {
            let (exec, backend) = exec_secrets();
            seal_core(&exec, &alice(), MOUNT_PATH, b"v1").expect("create");
            assert!(backend.versions.lock().unwrap().contains_key(MOUNT_PATH));
            exec.secret_mount_delete(MOUNT_PATH, &alice(), &crate::Preconditions::default(), false)
                .expect("owner may delete");
            assert!(!backend.versions.lock().unwrap().contains_key(MOUNT_PATH), "backend purged");
            assert!(exec.object_get(MOUNT_PATH, &alice()).is_none(), "reference removed");
        }
        /// R5: a purge of an ALREADY-absent backend key still succeeds (idempotent)
        /// — so a crashed half-delete (backend purged, reference not yet removed)
        /// can complete on retry.
        fn secret_mount_delete_is_idempotent_on_a_crashed_half_delete() {
            let (exec, backend) = exec_secrets();
            seal_core(&exec, &alice(), MOUNT_PATH, b"v1").expect("create");
            // Simulate the crash: the backend was already purged directly, but the
            // reference is still present (the half-delete this method must complete).
            backend.versions.lock().unwrap().remove(MOUNT_PATH);
            exec.secret_mount_delete(MOUNT_PATH, &alice(), &crate::Preconditions::default(), false)
                .expect("idempotent purge lets the crashed half-delete complete");
            assert!(exec.object_get(MOUNT_PATH, &alice()).is_none());
        }
        fn secret_mount_delete_backend_failure_leaves_the_reference_untouched() {
            let (exec, backend) = exec_secrets();
            seal_core(&exec, &alice(), MOUNT_PATH, b"v1").expect("create");
            backend.set_fail(true);
            let err =
                exec.secret_mount_delete(MOUNT_PATH, &alice(), &crate::Preconditions::default(), false).unwrap_err();
            assert!(matches!(err, InvokeError::Unavailable(_)), "got {err:?}");
            assert!(exec.object_get(MOUNT_PATH, &alice()).is_some(), "R5: a failed purge leaves the reference");
        }
        crate::tests::test_support::run_cases!(
            secret_mount_delete_purges_backend_then_removes_the_reference,
            secret_mount_delete_is_idempotent_on_a_crashed_half_delete,
            secret_mount_delete_backend_failure_leaves_the_reference_untouched,
        );
    }

    // ---- ADR-0100 D4: `restact.policy` at the two data-plane decisions the
    // blob/meta/JSON pins in `spans_tests.rs` do not reach ----

    fn capture_policy_spans(f: impl FnOnce()) -> Vec<crate::telemetry::test_capture::CapturedSpan> {
        use tracing_subscriber::layer::SubscriberExt as _;
        let layer = crate::telemetry::test_capture::CaptureLayer::new();
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
        f();
        layer.spans_named("restact.policy")
    }

    #[test]
    fn secret_mount_delete_denies_a_stranger_cases() {
        /// R3/oracle-avoidance: a stranger with no read access to a born-private
        /// reference gets `NotFound` (absent-indistinguishable), never a `Forbidden`
        /// that would confirm the reference exists.
        fn secret_mount_delete_denies_a_stranger_as_not_found() {
            let (exec, _backend) = exec_secrets();
            seal_core(&exec, &alice(), MOUNT_PATH, b"v1").expect("create");
            let err =
                exec.secret_mount_delete(MOUNT_PATH, &bob(), &crate::Preconditions::default(), false).unwrap_err();
            assert!(matches!(err, InvokeError::NotFound), "got {err:?}");
            // The reference is untouched.
            assert!(exec.object_get(MOUNT_PATH, &alice()).is_some());
        }
        fn secret_mount_delete_of_a_never_created_reference_is_not_found() {
            let (exec, _backend) = exec_secrets();
            let err =
                exec.secret_mount_delete(MOUNT_PATH, &alice(), &crate::Preconditions::default(), false).unwrap_err();
            assert!(matches!(err, InvokeError::NotFound), "got {err:?}");
        }
        /// The mediated secrets mount's delete pre-check is an authorizing decision
        /// of its own (it refuses before any backend I/O), so a refused stranger
        /// records exactly one `restact.policy{decision=deny}`.
        fn secret_mount_delete_refusal_records_one_policy_deny_span() {
            let (exec, _backend) = exec_secrets();
            seal_core(&exec, &alice(), MOUNT_PATH, b"v1").expect("create");
            let policies = capture_policy_spans(|| {
                let err =
                    exec.secret_mount_delete(MOUNT_PATH, &bob(), &crate::Preconditions::default(), false).unwrap_err();
                assert!(matches!(err, InvokeError::NotFound), "got {err:?}");
            });
            assert_eq!(policies.len(), 1, "one restact.policy span per refused delete; got {policies:?}");
            assert_eq!(policies[0].fields.get("restact.policy.decision").map(String::as_str), Some("deny"));
            assert_eq!(policies[0].fields.get("restact.policy.reason").map(String::as_str), Some("policy"));
        }
        crate::tests::test_support::run_cases!(
            secret_mount_delete_denies_a_stranger_as_not_found,
            secret_mount_delete_of_a_never_created_reference_is_not_found,
            secret_mount_delete_refusal_records_one_policy_deny_span,
        );
    }

    // ---- R2-I1 (round 2): the object-delete cascade's store-first
    // ordering, unpinned in fix round 3 (a whole-block revert to
    // registry-first-then-`let _ =` left 1068/1068 passing). Mirrors
    // `wasm_exec::manage::remove_tests`'s pin exactly, one level up: a coupled
    // (cascade=true) object delete whose store write is refused must (a) return
    // `Err(InvokeError::Refused{code:"unavailable",..})`, (b) leave the bound verb
    // still served, and (c) leave the manifest byte-unchanged — the cascade's
    // `store.delete_deployment` call must run BEFORE `registry.remove_exact`.

    /// A minimal, importless wasm COMPONENT built from WAT at test time — same
    /// technique as `wasm_exec::manage::remove_tests::tiny_component`, avoiding
    /// the unbuilt `demo.wasm` fixture this cluster's other cascade tests need.
    fn r2i1_tiny_component() -> Vec<u8> {
        crate::tests::link_at_deploy_tests::verb_component("")
    }

    fn r2i1_opts() -> crate::wasm_exec::DeployOptions {
        crate::wasm_exec::DeployOptions {
            http: None,
            kind: VerbKind::Action,
            limits: Limits::default(),
            allowed_calls: HashSet::new(),
            source_media_type: "application/wasm".to_string(),
            // Owned by "thing-owner" (not "anonymous") so the cascade's own
            // fail-closed pre-check (`dv.policy.allows(Action::Manage, principal)`)
            // admits the SAME principal that owns and deletes the object below —
            // a real end-to-end coupled-mode delete, not just the store-first
            // ordering in isolation.
            policy: Policy::default_for("thing-owner"),
            grant_compose: false,
            grant_data: false,
            grant_event: false,
            grant_llm: false,
            produces: None,
            description: None,
            requires: Vec::new(),
            schemas: Default::default(),
            runs_as_owner: false,
            invoker_grant: false,
            paused: false,
            deployed_by: None,
            stamp: Default::default(),
        }
    }

    fn thing_owner() -> Principal {
        Principal { subject: Some("thing-owner".into()), ..Default::default() }
    }

    #[test]
    fn buffered_undeclared_write_records_cases() {
        /// The verb-bound `object.set` on an UNDECLARED property of an OWNED object
        /// is gated by the object-level write policy: one `restact.policy` span per
        /// decision, `deny` for a stranger and `allow` for the owner.
        fn buffered_undeclared_write_records_one_policy_span_per_decision() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            put_protected(&exec, "vault/1", "alice", r#"{"read":["public"],"write":["owner"]}"#, &[("body", "v")]);
            let instance = exec.ctx.store.get_attrs("vault/1").expect("attrs");
            let shared = BTreeMap::new();
            for (who, want) in [(bob(), "deny"), (alice(), "allow")] {
                let policies = capture_policy_spans(|| {
                    let r =
                        exec.ctx.buffered_prop_write_check("vault/1", &instance, &shared, "vault/1", &who, "x", false);
                    assert_eq!(r.is_ok(), want == "allow", "{want}: unexpected gate result");
                });
                assert_eq!(policies.len(), 1, "{want}: one restact.policy span; got {policies:?}");
                assert_eq!(policies[0].fields.get("restact.policy.decision").map(String::as_str), Some(want));
            }
        }
        // Span-volume measurement for a SUCCESSFUL secrets-mount delete, not just the already-pinned refusal above.
        // Printed with `--nocapture`; asserted only as a sanity floor, never an exact-count regression pin.

        /// A successful secrets-mount delete gates on TWO data-plane authorizing
        /// decisions: `secret_mount_delete`'s own mediated pre-check (this file,
        /// above) PLUS the ordinary object-delete permission gate `object_delete`
        /// mints internally for the underlying reference removal.
        fn b6_step0_span_volume_secret_mount_delete_by_owner() {
            let (exec, _backend) = exec_secrets();
            seal_core(&exec, &alice(), MOUNT_PATH, b"v1").expect("create");
            let policies = capture_policy_spans(|| {
                exec.secret_mount_delete(MOUNT_PATH, &alice(), &crate::Preconditions::default(), false)
                    .expect("owner delete should succeed");
            });
            println!(
                "B.6 step 0 span-volume: {} restact.policy spans for one successful secrets-mount \
                 delete",
                policies.len()
            );
            assert!(
                !policies.is_empty(),
                "sanity floor: a successful delete must record at least one restact.policy span; \
                 captured: {policies:?}"
            );
            assert!(
                policies.iter().all(|p| p.fields.get("restact.policy.decision").map(String::as_str) == Some("allow")),
                "every restact.policy span on a SUCCESSFUL delete must be an allow decision; \
                 got {policies:?}"
            );
        }
        fn object_delete_cascade_refused_by_a_corrupt_manifest_errors_and_leaves_the_verb_served_and_the_file_untouched(
        ) {
            let dir = tempfile::tempdir().expect("tempdir");
            let store: Arc<dyn VerbStore> = Arc::new(crate::store::FsStore::open(dir.path()).expect("open FsStore"));
            let exec = WasmtimeExecutor::new(store).expect("executor");
            // A verb bound exactly to "thing" (coupled shape), owned by
            // the same principal that will own and delete the object.
            exec.deploy("thing:poke", &r2i1_tiny_component(), r2i1_opts()).expect("deploy the bound verb");
            // The object is created directly here (this level bypasses the HTTP
            // object-binding gate, same as `manage::remove_tests`): a first PUT by thing_owner auto-assigns
            // `$owner` to her (no `$owner` supplied — an explicit one on a CREATE
            // is refused, because ownership is fixed, ADR-0111), so the
            // delete-gate and the cascade's write-authority check both admit her.
            let mut attrs = BTreeMap::new();
            attrs.insert("body".to_string(), serde_json::Value::from("hi".to_string()));
            exec.object_put("thing", &thing_owner(), attrs, None).expect("create the object");
            assert!(exec.resolve_kind("thing:poke").is_some(), "sanity: the bound verb is served pre-refusal");

            let manifest_path = dir.path().join("deployments.json");
            let before = std::fs::read(&manifest_path).expect("read manifest before corruption");
            std::fs::write(&manifest_path, b"not json at all").expect("corrupt the manifest");

            let result = exec.object_delete("thing", &thing_owner(), crate::wasm_exec::CascadeMode::Cascade, None);
            match &result {
                Err(InvokeError::Refused { code, .. }) => {
                    assert_eq!(code, "unavailable", "wrong refusal code: {result:?}");
                }
                other => panic!(
                    "a refused cascade delete must return Err(InvokeError::Refused{{code:\"unavailable\",..}}), got {other:?}"
                ),
            }
            assert!(
                exec.resolve_kind("thing:poke").is_some(),
                "the bound verb must still be served after a refused cascade delete — the registry \
                 entry must survive a store refusal, never desync from disk"
            );
            let after = std::fs::read(&manifest_path).expect("read manifest after refused cascade delete");
            assert_eq!(
                after, b"not json at all",
                "a refused cascade delete must never touch the (corrupted) manifest file"
            );
            assert_ne!(before, after);
        }
        crate::tests::test_support::run_cases!(
            buffered_undeclared_write_records_one_policy_span_per_decision,
            b6_step0_span_volume_secret_mount_delete_by_owner,
            object_delete_cascade_refused_by_a_corrupt_manifest_errors_and_leaves_the_verb_served_and_the_file_untouched,
        );
    }

    #[test]
    fn object_delete_cascade_needs_cases() {
        /// ADR-0030: the object-delete cascade removes a verb only for a caller who could remove it directly,
        /// and removing a verb needs `manage` (owner-only, ADR-0060 D3). A `write` grantee who owns the object
        /// is refused, with the object and the verb left in place; the verb's owner deleting it cascades.
        /// Kills: the cascade precheck asking for `write` instead of `manage`.
        fn object_delete_cascade_needs_manage_on_each_bound_verb_not_write() {
            let deputy = || Principal { subject: Some("deputy".into()), ..Default::default() };
            let verb_owner = || Principal { subject: Some("verb-owner".into()), ..Default::default() };
            let build = || {
                let dir = tempfile::tempdir().expect("tempdir");
                let store: Arc<dyn VerbStore> =
                    Arc::new(crate::store::FsStore::open(dir.path()).expect("open FsStore"));
                let exec = WasmtimeExecutor::new(store).expect("executor");
                let mut opts = r2i1_opts();
                opts.policy = Policy::default_for("verb-owner");
                opts.policy.write = vec![crate::policy::Subject::Owner, crate::policy::Subject::Sub("deputy".into())];
                exec.deploy("thing:poke", &r2i1_tiny_component(), opts).expect("deploy the bound verb");
                (dir, exec)
            };
            let mut attrs = BTreeMap::new();
            attrs.insert("body".to_string(), serde_json::Value::from("hi".to_string()));

            // The deputy owns the object and holds only `write` on the verb.
            let (_dir, exec) = build();
            exec.object_put("thing", &deputy(), attrs.clone(), None).expect("deputy creates the object");
            assert!(exec.resolve_kind("thing:poke").is_some(), "sanity: the verb is served");
            let refused = exec.object_delete("thing", &deputy(), crate::wasm_exec::CascadeMode::Cascade, None);
            assert!(
                matches!(refused, Err(InvokeError::Forbidden(_))),
                "a write-only grantee must not cascade-remove a verb it cannot DELETE :code; got {refused:?}"
            );
            assert!(exec.resolve_kind("thing:poke").is_some(), "the refused cascade must leave the verb deployed");
            assert!(exec.verb_code("thing:poke").is_some(), "the refused cascade must leave the verb's code served");
            assert!(
                exec.object_get("thing", &deputy()).is_some(),
                "the refused cascade must leave the object in place"
            );

            // Control: the verb's owner, who owns the object too, cascades.
            let (_dir2, exec2) = build();
            exec2.object_put("thing", &verb_owner(), attrs, None).expect("owner creates the object");
            exec2
                .object_delete("thing", &verb_owner(), crate::wasm_exec::CascadeMode::Cascade, None)
                .expect("the verb's owner may cascade-delete");
            assert!(exec2.resolve_kind("thing:poke").is_none(), "the owner's cascade removes the bound verb");
        }
        /// The tombstone of a marked anchor is written before the cascade removes anything, so a write fault
        /// refuses the whole delete: the bound verb is still served and still stored, and the object stays
        /// (ADR-0158 D4). Asserts the fault fired. Kills: the tombstone written after the cascade.
        fn a_tombstone_fault_on_a_cascade_delete_leaves_the_bound_verb_in_place() {
            let faulty = crate::tests::fault_store_tests::FaultStore::new(Arc::new(crate::store::MemStore::new()));
            let mut exec = WasmtimeExecutor::new(faulty.clone()).expect("executor");
            exec.set_policy_inheritance(true);
            exec.deploy("thing:poke", &r2i1_tiny_component(), r2i1_opts()).expect("deploy the bound verb");
            let mut attrs = BTreeMap::new();
            attrs.insert(
                "$policy".to_string(),
                serde_json::Value::from(
                    r#"{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}"#.to_string(),
                ),
            );
            exec.object_put("thing", &thing_owner(), attrs, None).expect("a marked anchor");
            let injected = faulty.injected();
            faulty.fail_put_attrs("@replay-floor/thing");
            let r = exec.object_delete("thing", &thing_owner(), crate::wasm_exec::CascadeMode::Cascade, None);
            assert!(faulty.injected() > injected, "the tombstone write was never attempted: {r:?}");
            assert!(matches!(r, Err(InvokeError::Unavailable(_))), "{r:?}");
            assert!(exec.resolve_kind("thing:poke").is_some(), "the verb is still served");
            assert!(faulty.deployment("thing:poke").expect("read").is_some(), "and still stored");
            assert!(faulty.get_attrs("thing").expect("read").contains_key("$owner"), "the object stays");
        }
        /// The parent's replacement of a worker's `pending` is a compare-and-set: a store already holding a
        /// newer real mark (another authorization change landed since the worker committed) keeps it, an
        /// absent mark is not invented, and `pending` becomes a real mark of this bus (ADR-0158 D11).
        /// Kills: an unconditional overwrite; a replacement that stamps an object that was never pending.
        fn replacing_pending_never_overwrites_a_newer_mark() {
            let store: Arc<dyn crate::store::Store> = Arc::new(crate::store::MemStore::new());
            let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
            let (epoch, _) = exec.event_bus().replay_mark().expect("an in-process bus has a mark");
            let mark_of = |path: &str| {
                store
                    .get_attrs(path)
                    .expect("read")
                    .get(crate::replay_floor::ATTR)
                    .and_then(|v| v.as_str().map(String::from))
            };
            let put = |path: &str, mark: Option<&str>| {
                let mut a = crate::store::Attrs::new();
                a.insert("$owner".to_string(), "alice".into());
                if let Some(m) = mark {
                    a.insert(crate::replay_floor::ATTR.to_string(), m.into());
                }
                store.put_attrs(path, &a).expect("seed");
            };
            for _ in 0..3 {
                exec.event_bus().publish("noise", "note", "{}");
            }
            let newer = format!("{epoch}:2");
            put("held", Some(&newer));
            put("pending", Some("pending"));
            put("qualified", Some(&format!("pending:{epoch}")));
            put("none", None);
            for p in ["held", "pending", "qualified", "none"] {
                exec.replace_pending_replay_floor(p);
            }
            assert_eq!(mark_of("held").as_deref(), Some(newer.as_str()), "a real mark is not replaced");
            assert_eq!(mark_of("none"), None, "an object with no mark is not stamped");
            assert_eq!(
                mark_of("pending"),
                Some(format!("{epoch}:3")),
                "pending becomes the bus high-water of this epoch"
            );
            assert_eq!(mark_of("qualified"), Some(format!("{epoch}:3")), "so does an epoch-qualified pending");
        }
        crate::tests::test_support::run_cases!(
            object_delete_cascade_needs_manage_on_each_bound_verb_not_write,
            a_tombstone_fault_on_a_cascade_delete_leaves_the_bound_verb_in_place,
            replacing_pending_never_overwrites_a_newer_mark,
        );
    }

    // ---- restact#284: a declared property's ACL may only NARROW the
    // object's own grant (hardening batch, test-first). Each test below fails on the
    // unfixed host for the reason in its doc comment. ----

    /// Seed `doc/1` (owner alice, default policy = owner-only write) with a declared
    /// instance member whose ACL is `read`/`write`, declared by `decl_owner`.
    fn narrow_fixture(
        decl_owner: &str,
        read: Subject,
        write: Subject,
        policy_json: Option<&str>,
        body: &[(&str, &str)],
    ) -> WasmtimeExecutor {
        let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
        let exec = WasmtimeExecutor::new(store).expect("executor");
        exec.ctx.registry.insert(
            "doc/1",
            "edit",
            verb_owned_by(decl_owner, acl_pdef("pub", PropScope::Instance, read, write)),
        );
        match policy_json {
            Some(p) => put_protected(&exec, "doc/1", "alice", p, body),
            // Anyone reads it, so a refused write is `forbidden`; only alice writes or deletes.
            None => put_protected(
                &exec,
                "doc/1",
                "alice",
                r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#,
                body,
            ),
        }
        exec
    }

    #[test]
    fn a_tombstone_fault_cases() {
        /// The same for a secrets mount: a tombstone fault refuses the delete before the backend purge, so the
        /// secret survives with its reference. Kills: the tombstone written after the purge.
        fn a_tombstone_fault_on_a_secret_mount_delete_keeps_the_secret() {
            use std::sync::Mutex;
            struct Mem(Mutex<std::collections::HashMap<String, u64>>);
            impl crate::secrets::SecretsBackend for Mem {
                fn put(&self, key: &str, _v: &[u8]) -> std::io::Result<crate::secrets::SecretMeta> {
                    self.0.lock().unwrap().insert(key.to_string(), 1);
                    Ok(crate::secrets::SecretMeta { version: 1, created_at_unix: 1, updated_at_unix: 1 })
                }
                fn meta(&self, key: &str) -> std::io::Result<Option<crate::secrets::SecretMeta>> {
                    Ok(self.0.lock().unwrap().get(key).map(|_| crate::secrets::SecretMeta {
                        version: 1,
                        created_at_unix: 1,
                        updated_at_unix: 1,
                    }))
                }
                fn delete(&self, key: &str) -> std::io::Result<()> {
                    self.0.lock().unwrap().remove(key);
                    Ok(())
                }
                fn resolve(&self, _k: &str) -> std::io::Result<Option<Zeroizing<Vec<u8>>>> {
                    Ok(None)
                }
                fn ping(&self) -> std::io::Result<()> {
                    Ok(())
                }
                fn label(&self) -> &'static str {
                    "mem (test)"
                }
            }
            const PATH: &str = "ws/w1/secrets/k";
            let faulty = crate::tests::fault_store_tests::FaultStore::new(Arc::new(crate::store::MemStore::new()));
            let mut exec = WasmtimeExecutor::new(faulty.clone()).expect("executor");
            exec.set_policy_inheritance(true);
            exec.set_secrets_mount_pattern(Some("ws/{ws}/secrets/{name}".to_string()));
            let backend = Arc::new(Mem(Mutex::new(Default::default())));
            exec.set_secrets_backend(backend.clone());
            seal_core(&exec, &thing_owner(), PATH, b"v").expect("create the secret");
            // The mount carries a marked policy, as a stored record can.
            let mut stored = faulty.get_attrs(PATH).expect("read");
            stored.insert(
                "$policy".to_string(),
                serde_json::Value::from(
                    r#"{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}"#.to_string(),
                ),
            );
            faulty.put_attrs(PATH, &stored).expect("mark it");
            let injected = faulty.injected();
            faulty.fail_put_attrs(&format!("@replay-floor/{PATH}"));
            let r = exec.secret_mount_delete(PATH, &thing_owner(), &crate::Preconditions::default(), false);
            assert!(faulty.injected() > injected, "the tombstone write was never attempted: {r:?}");
            assert!(matches!(r, Err(InvokeError::Unavailable(_))), "{r:?}");
            assert!(backend.0.lock().unwrap().contains_key(PATH), "the secret value was not purged");
            assert!(faulty.get_attrs(PATH).expect("read").contains_key("$owner"), "and its reference stays");
        }
        /// #284 (a), bound `set`: a declared `write:[public]` member on alice's object
        /// (default policy, owner-only write) must NOT admit bob. RED today: the declared
        /// arm consults the ACL only, so bob is admitted.
        fn narrow_buffered_set_declared_public_acl_does_not_widen_past_object_policy() {
            let exec = narrow_fixture("carol", Subject::Public, Subject::Public, None, &[]);
            let instance = exec.ctx.store.get_attrs("doc/1").expect("attrs");
            let shared = BTreeMap::new();
            let r = exec.ctx.buffered_prop_write_check("doc/1", &instance, &shared, "doc/1", &bob(), "pub", false);
            assert!(
                matches!(r, Err(Deny::Forbidden(_))),
                "bob lacks the object's write grant; the ACL may only narrow"
            );
            let r = exec.ctx.buffered_prop_write_check("doc/1", &instance, &shared, "doc/1", &alice(), "pub", false);
            assert!(matches!(r, Ok(false)), "the owner holds both grants");
        }
        /// #284 (b), data-plane write core (`check_object_write` via `object_put`): same
        /// widening, and the denial must leave the object untouched. RED today.
        fn narrow_object_put_declared_public_acl_does_not_widen_past_object_policy() {
            let exec = narrow_fixture("carol", Subject::Public, Subject::Public, None, &[]);
            let mut inc = BTreeMap::new();
            inc.insert("pub".to_string(), serde_json::Value::from("x".to_string()));
            let r = exec.object_put("doc/1", &bob(), inc.clone(), None);
            assert!(
                matches!(r, Err(InvokeError::Forbidden(_))),
                "bob's PUT of a declared public member on alice's object must be 403: {r:?}"
            );
            assert_eq!(exec.ctx.store.get_attrs("doc/1").unwrap().get("pub"), None, "a refused PUT persists nothing");
            assert!(exec.object_put("doc/1", &alice(), inc, None).is_ok());
        }
        crate::tests::test_support::run_cases!(
            a_tombstone_fault_on_a_secret_mount_delete_keeps_the_secret,
            narrow_buffered_set_declared_public_acl_does_not_widen_past_object_policy,
            narrow_object_put_declared_public_acl_does_not_widen_past_object_policy,
        );
    }

    #[test]
    fn narrow_mixed_declared_cases() {
        /// #284 (b'), mixed PUT: one declared (ACL admits) plus one undeclared member by a
        /// principal without the object grant is all-or-nothing refused. RED today? The
        /// undeclared member already refuses it, so this PASSES today and pins the
        /// all-or-nothing contract through the change.
        fn narrow_mixed_declared_and_undeclared_put_is_all_or_nothing() {
            let exec = narrow_fixture("carol", Subject::Public, Subject::Public, None, &[]);
            let mut inc = BTreeMap::new();
            inc.insert("pub".to_string(), serde_json::Value::from("x".to_string()));
            inc.insert("other".to_string(), serde_json::Value::from("y".to_string()));
            let r = exec.object_put("doc/1", &bob(), inc, None);
            assert!(matches!(r, Err(InvokeError::Forbidden(_))), "{r:?}");
            let a = exec.ctx.store.get_attrs("doc/1").unwrap();
            assert!(!a.contains_key("pub") && !a.contains_key("other"), "{a:?}");
        }
        /// #284 (c): the object grant is checked BEFORE `final`. A principal without the
        /// grant gets Forbidden (never PropertyFinal, which would be an oracle for "already
        /// set"). RED today: bob gets PropertyFinal on both write cores.
        fn narrow_object_grant_precedes_final() {
            let exec = narrow_fixture("carol", Subject::Public, Subject::Public, None, &[("pub", "v")]);
            // Make the member write-once.
            exec.ctx.registry.insert(
                "doc/1",
                "edit",
                verb_owned_by("carol", {
                    let mut p = acl_pdef("pub", PropScope::Instance, Subject::Public, Subject::Public);
                    p.final_ = true;
                    p
                }),
            );
            let instance = exec.ctx.store.get_attrs("doc/1").expect("attrs");
            let shared = BTreeMap::new();
            let r = exec.ctx.buffered_prop_write_check("doc/1", &instance, &shared, "doc/1", &bob(), "pub", false);
            assert!(matches!(r, Err(Deny::Forbidden(_))), "bound set: no object grant -> Forbidden, not PropertyFinal");
            let mut inc = BTreeMap::new();
            inc.insert("pub".to_string(), serde_json::Value::from("w".to_string()));
            let r = exec.object_put("doc/1", &bob(), inc, None);
            assert!(
                matches!(r, Err(InvokeError::Forbidden(_))),
                "data plane: no object grant -> Forbidden, not PropertyFinal: {r:?}"
            );
        }
        /// #284 (d): first-writer semantics are preserved. An EXISTING object with no
        /// `$owner`, and an ABSENT object, admit the first declared write (the creation
        /// gate / first-writer-owns decides). PASSES today; pins the carve-out.
        fn narrow_ownerless_and_absent_objects_admit_first_declared_write() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            exec.ctx.registry.insert(
                "doc",
                "edit",
                verb_owned_by("carol", acl_pdef("pub", PropScope::Instance, Subject::Public, Subject::Public)),
            );
            let empty = BTreeMap::new();
            let shared = BTreeMap::new();
            assert!(matches!(
                exec.ctx.buffered_prop_write_check("doc/new", &empty, &shared, "doc", &bob(), "pub", false),
                Ok(false)
            ));
            let mut ownerless = BTreeMap::new();
            ownerless.insert("note".to_string(), serde_json::Value::from("n".to_string()));
            assert!(matches!(
                exec.ctx.buffered_prop_write_check("doc/old", &ownerless, &shared, "doc", &bob(), "pub", false),
                Ok(false)
            ));
        }
        crate::tests::test_support::run_cases!(
            narrow_mixed_declared_and_undeclared_put_is_all_or_nothing,
            narrow_object_grant_precedes_final,
            narrow_ownerless_and_absent_objects_admit_first_declared_write,
        );
    }

    /// Hardening fix round 1, I1: run a bound declared-member write through the
    /// conditional commit after `store_now` replaced the object the snapshot saw.
    /// Returns the object's stored attrs afterwards.
    fn i1_commit_declared(
        snapshot: Option<(&str, Option<&str>)>,
        store_now: (&str, Option<&str>),
        write: Subject,
        writer: &Principal,
    ) -> crate::store::Attrs {
        let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
        let exec = WasmtimeExecutor::new(store).expect("executor");
        let mk = || verb_owned_by("carol", acl_pdef("pub", PropScope::Instance, Subject::Public, write.clone()));
        exec.ctx.registry.insert("doc/1", "edit", mk());
        let dv = mk();
        let put = |owner: &str, policy: Option<&str>| {
            let mut attrs = BTreeMap::new();
            attrs.insert("$owner".to_string(), serde_json::Value::from(owner.to_string()));
            if let Some(p) = policy {
                attrs.insert("$policy".to_string(), serde_json::Value::from(p.to_string()));
            }
            exec.ctx.store.put_attrs("doc/1", &attrs).expect("seed");
        };
        if let Some((o, p)) = snapshot {
            put(o, p);
        }
        let mut d = super::load_object_snapshot(&exec.ctx, "doc/1", "doc/1", &dv, writer);
        // The buffer-time gate passes (empty or permissive snapshot) ...
        assert!(
            matches!(
                exec.ctx.buffered_prop_write_check(
                    "doc/1",
                    &d.instance_attrs,
                    &d.shared_attrs,
                    "doc/1",
                    writer,
                    "pub",
                    false,
                ),
                Ok(false)
            ),
            "the buffered write must pass at buffer time for this race to exist"
        );
        d.instance_attrs.insert("pub".into(), "x".into());
        d.wrote_instance.insert("pub".into());
        // ... then the object is created / narrowed by someone else before commit.
        put(store_now.0, store_now.1);
        super::persist_object_data(&exec.ctx, &d, writer);
        exec.ctx.store.get_attrs("doc/1").expect("attrs")
    }

    #[test]
    fn i1_commit_cases() {
        /// I1 (ADR-0112 D7/D8): a declared-member write buffered while the object was
        /// ABSENT must be rechecked at the conditional commit: alice created and owns the
        /// object (default policy, owner-only write) in the meantime, so bob's declared
        /// public-write member must not land. RED before the fix: only undeclared members
        /// were rechecked.
        fn i1_commit_rechecks_declared_member_after_concurrent_create() {
            let after = i1_commit_declared(None, ("alice", None), Subject::Public, &bob());
            assert!(!after.contains_key("pub"), "bob's declared write must be dropped at commit: {after:?}");
        }
        /// I1: the same when the object existed and was NARROWED mid-invocation.
        fn i1_commit_rechecks_declared_member_after_policy_narrowing() {
            let after = i1_commit_declared(
                Some(("alice", Some(r#"{"read":["public"],"write":["public"]}"#))),
                ("alice", Some(r#"{"read":["public"],"write":["owner"]}"#)),
                Subject::Public,
                &bob(),
            );
            assert!(!after.contains_key("pub"), "the narrowed policy must veto the buffered declared write: {after:?}");
        }
        /// I1 control: the creator's own declared write still lands when nobody raced.
        fn i1_commit_lands_declared_member_for_the_creator() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            let mk = || verb_owned_by("carol", acl_pdef("pub", PropScope::Instance, Subject::Public, Subject::Owner));
            exec.ctx.registry.insert("doc/1", "edit", mk());
            let dv = mk();
            let mut d = super::load_object_snapshot(&exec.ctx, "doc/1", "doc/1", &dv, &bob());
            d.instance_attrs.insert("pub".into(), "x".into());
            d.wrote_instance.insert("pub".into());
            super::persist_object_data(&exec.ctx, &d, &bob());
            let after = exec.ctx.store.get_attrs("doc/1").expect("attrs");
            assert_eq!(after.str_of("pub"), Some("x"));
            assert_eq!(after.str_of("$owner"), Some("bob"));
        }
        crate::tests::test_support::run_cases!(
            i1_commit_rechecks_declared_member_after_concurrent_create,
            i1_commit_rechecks_declared_member_after_policy_narrowing,
            i1_commit_lands_declared_member_for_the_creator,
        );
    }

    #[test]
    fn s375_commit_backstop_drops_cases() {
        /// restact#375, the commit-time backstop (`persist_object_data`): a bound write to an
        /// EXISTING ownerless object passes the per-call gate while nothing governs it, then a
        /// governing anchor (write: alice only) appears before the commit. The commit must drop
        /// bob's write. Reverting the backstop's `decided_as_creation(fresh)` to `created`
        /// lands the write and fails this test.
        fn s375_commit_backstop_drops_a_write_to_an_ownerless_object_a_new_anchor_governs() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let mut exec = WasmtimeExecutor::new(store).expect("executor");
            exec.set_policy_inheritance(true);
            let mk = || verb_owned_by("carol", acl_pdef("pub", PropScope::Instance, Subject::Public, Subject::Public));
            exec.ctx.registry.insert("doc/1", "edit", mk());
            let dv = mk();
            let mut legacy = BTreeMap::new();
            legacy.insert("note".to_string(), serde_json::Value::from("legacy".to_string()));
            exec.ctx.store.put_attrs("doc/1", &legacy).expect("seed ownerless");
            let mut d = super::load_object_snapshot(&exec.ctx, "doc/1", "doc/1", &dv, &bob());
            assert!(
                matches!(
                    exec.ctx.buffered_prop_write_check(
                        "doc/1",
                        &d.instance_attrs,
                        &d.shared_attrs,
                        "doc/1",
                        &bob(),
                        "pub",
                        false,
                    ),
                    Ok(false)
                ),
                "ungoverned, the per-call gate passes"
            );
            d.instance_attrs.insert("pub".into(), "x".into());
            d.wrote_instance.insert("pub".into());
            // The anchor appears between the per-call gate and the commit.
            let mut anchor = BTreeMap::new();
            anchor.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
            anchor.insert(
                "$policy".to_string(),
                serde_json::Value::from(r#"{"read":["public"],"write":["sub:alice"],"inherit":true}"#.to_string()),
            );
            exec.ctx.store.put_attrs("doc", &anchor).expect("seed anchor");
            super::persist_object_data(&exec.ctx, &d, &bob());
            let after = exec.ctx.store.get_attrs("doc/1").expect("attrs");
            assert!(!after.contains_key("pub"), "bob's write must be dropped at commit: {after:?}");
            assert_eq!(after.str_of("note"), Some("legacy"));
        }
        /// #284 (e) + F2: `get-at`'s SHARED arm must also apply the addressed object's
        /// read gate (the read half). RED today: the shared arm checks the ACL
        /// only, so bob reads shared state through alice's read-denied object path.
        fn narrow_get_at_shared_arm_requires_object_read() {
            let exec = narrow_fixture("alice", Subject::Public, Subject::Public, Some(r#"{"read":["owner"]}"#), &[]);
            // Re-declare as shared scope; seed the shared value at @shared/<def_path>.
            exec.ctx.registry.insert(
                "doc/1",
                "edit",
                verb_owned_by("alice", acl_pdef("pub", PropScope::Shared, Subject::Public, Subject::Public)),
            );
            let mut sh = BTreeMap::new();
            sh.insert("pub".to_string(), serde_json::Value::from("counter=7".to_string()));
            exec.ctx.store.put_attrs("@shared/doc/1", &sh).expect("seed shared");
            assert_eq!(
                exec.ctx.object_get_at("doc/1", "pub", &bob()),
                None,
                "bob cannot read doc/1 (policy.read=[owner]); the shared arm must not bypass that"
            );
            assert_eq!(
                exec.ctx.object_get_at("doc/1", "pub", &alice()).as_ref().and_then(|v| v.as_str()),
                Some("counter=7"),
                "the owner still reads the shared value"
            );
        }
        /// #284 (f): narrowing inside the grant. Object `$policy.write:[owner, sub:bob]`
        /// plus an ACL `write:[owner]` (declaring owner alice) refuses bob. PASSES today
        /// (the ACL alone refuses him); it pins "the ACL still narrows" through the change.
        fn narrow_acl_still_narrows_inside_the_object_grant() {
            let exec = narrow_fixture(
                "alice",
                Subject::Public,
                Subject::Owner,
                Some(r#"{"read":["public"],"write":["owner","sub:bob"]}"#),
                &[],
            );
            let instance = exec.ctx.store.get_attrs("doc/1").expect("attrs");
            let shared = BTreeMap::new();
            let r = exec.ctx.buffered_prop_write_check("doc/1", &instance, &shared, "doc/1", &bob(), "pub", false);
            assert!(matches!(r, Err(Deny::PropertyForbidden(_))));
        }
        crate::tests::test_support::run_cases!(
            s375_commit_backstop_drops_a_write_to_an_ownerless_object_a_new_anchor_governs,
            narrow_get_at_shared_arm_requires_object_read,
            narrow_acl_still_narrows_inside_the_object_grant,
        );
    }

    #[test]
    fn narrow_both_grants_admit_cases() {
        /// #284 (g): when BOTH grants admit bob (policy.write has sub:bob, ACL public),
        /// he writes. Guards against over-tightening. PASSES today and after.
        fn narrow_both_grants_admit() {
            let exec = narrow_fixture(
                "carol",
                Subject::Public,
                Subject::Public,
                Some(r#"{"read":["public"],"write":["owner","sub:bob"]}"#),
                &[],
            );
            let instance = exec.ctx.store.get_attrs("doc/1").expect("attrs");
            let shared = BTreeMap::new();
            assert!(matches!(
                exec.ctx.buffered_prop_write_check("doc/1", &instance, &shared, "doc/1", &bob(), "pub", false),
                Ok(false)
            ));
            let mut inc = BTreeMap::new();
            inc.insert("pub".to_string(), serde_json::Value::from("x".to_string()));
            assert!(exec.object_put("doc/1", &bob(), inc, None).is_ok());
        }
        /// F1: `owner` in a property ACL is the OBJECT's `$owner`, not the
        /// declaring verb's owner. Declared by carol, `write:[owner]`, object owned by
        /// alice with `$policy.write:["public"]` so only the ACL discriminates: alice is
        /// admitted and carol refused. RED today (the matcher resolves to carol).
        fn f1_owner_matcher_in_write_acl_is_the_objects_owner() {
            let exec = narrow_fixture(
                "carol",
                Subject::Public,
                Subject::Owner,
                Some(r#"{"read":["public"],"write":["public"]}"#),
                &[],
            );
            let instance = exec.ctx.store.get_attrs("doc/1").expect("attrs");
            let shared = BTreeMap::new();
            let r = exec.ctx.buffered_prop_write_check("doc/1", &instance, &shared, "doc/1", &alice(), "pub", false);
            assert!(matches!(r, Ok(false)), "the object's owner (alice) passes `owner`");
            let r = exec.ctx.buffered_prop_write_check("doc/1", &instance, &shared, "doc/1", &carol(), "pub", false);
            assert!(
                matches!(r, Err(Deny::PropertyForbidden(_))),
                "the declaring owner (carol) is not the object's owner"
            );
            let mut inc = BTreeMap::new();
            inc.insert("pub".to_string(), serde_json::Value::from("x".to_string()));
            assert!(
                exec.object_put("doc/1", &alice(), inc.clone(), None).is_ok(),
                "data plane: the object's owner passes `owner`"
            );
            assert!(
                matches!(exec.object_put("doc/1", &carol(), inc, None), Err(InvokeError::PropertyForbidden(_))),
                "data plane: the declaring owner is not the object's owner"
            );
        }
        /// F1, read half: `read:[owner]` admits the object's owner (alice), not the
        /// declaring owner (carol), on a publicly readable object. RED today.
        fn f1_owner_matcher_in_read_acl_is_the_objects_owner() {
            let exec = narrow_fixture(
                "carol",
                Subject::Owner,
                Subject::Public,
                Some(r#"{"read":["public"]}"#),
                &[("pub", "hidden")],
            );
            assert_eq!(
                exec.ctx.object_get_at("doc/1", "pub", &alice()).as_ref().and_then(|v| v.as_str()),
                Some("hidden"),
                "get-at: the object's owner reads it"
            );
            assert_eq!(
                exec.ctx.object_get_at("doc/1", "pub", &carol()),
                None,
                "get-at: the declaring owner is not the object's owner"
            );
            let a = exec.object_get("doc/1", &alice()).expect("alice reads doc/1");
            assert_eq!(a.str_of("pub"), Some("hidden"));
            let c = exec.object_get("doc/1", &carol()).unwrap_or_default();
            assert!(!c.contains_key("pub"), "GET: carol must not see it: {c:?}");
        }
        crate::tests::test_support::run_cases!(
            narrow_both_grants_admit,
            f1_owner_matcher_in_write_acl_is_the_objects_owner,
            f1_owner_matcher_in_read_acl_is_the_objects_owner,
        );
    }

    // ---- restact#205: the object plane fails CLOSED on an unreadable ancestor ----

    /// Inheritance-on host over a [`FaultStore`] (a store whose `get_attrs` can be
    /// armed to error per path, modelling a transient PG pool/connection error).
    /// Seeds, BEFORE any fault: a marked owner-only anchor `ws`, alice's policy-less
    /// child `ws/p1`, and a public sibling tree `other/x1`.
    fn exec_inherit_faulty() -> (WasmtimeExecutor, Arc<crate::tests::fault_store_tests::FaultStore>) {
        let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
        let store: Arc<dyn VerbStore> = fs.clone();
        let mut exec = WasmtimeExecutor::new(store).expect("executor");
        exec.set_policy_inheritance(true);
        seed(&exec, "ws", "alice", &[("$policy", &policy_json(true, &["owner"], &["owner"], &["owner"]))]);
        seed(&exec, "ws/p1", "alice", &[("body", "SECRET")]);
        seed(&exec, "other/x1", "anonymous", &[("body", "public")]);
        (exec, fs)
    }

    #[test]
    fn f10_inherited_value_requires_cases() {
        /// F10: an inherited value needs the caller's READ on the ancestor
        /// that holds it. `a` (owner-only read) stores `x`; `a/b` carries its own public
        /// read policy and declares `x` as inheritable. carol reads `a/b` and must NOT see
        /// `a`'s `x`. RED today (`inherited_value` never checks the ancestor).
        fn f10_inherited_value_requires_read_on_the_ancestor() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            let mut pd = acl_pdef("x", PropScope::Instance, Subject::Public, Subject::Public);
            pd.inherit = true;
            exec.ctx.registry.insert("a", "decl", verb_owned_by("alice", pd));
            put_protected(&exec, "a", "alice", r#"{"read":["owner"]}"#, &[("x", "ancestor-secret")]);
            put_protected(&exec, "a/b", "bob", r#"{"read":["public"]}"#, &[("note", "n")]);
            let seen = exec.object_get("a/b", &carol()).expect("a/b is public");
            assert_eq!(seen.str_of("note"), Some("n"));
            assert!(!seen.contains_key("x"), "GET a/b must not surface a's owner-only value: {seen:?}");
            assert_eq!(
                exec.ctx.object_get_at("a/b", "x", &carol()),
                None,
                "get-at must not surface a's owner-only value either"
            );
            // Control: a reader who CAN read the ancestor still inherits.
            assert_eq!(
                exec.ctx.object_get_at("a/b", "x", &alice()).as_ref().and_then(|v| v.as_str()),
                Some("ancestor-secret"),
                "a reader of the ancestor inherits"
            );
        }
        /// An ancestor record that cannot be READ (store error, not "absent") must deny
        /// the read of its descendants, never fall through to the public default. RED
        /// today: `nearest_marked_anchor` is `Err(_) => continue`, so the walk finds no
        /// anchor and `ws/p1` resolves to `read=[public]`.
        fn issue_205_ancestor_get_attrs_error_denies_reads_instead_of_defaulting_public() {
            let (exec, fs) = exec_inherit_faulty();
            // Control, no fault: the anchor governs, the stranger is denied, alice reads.
            assert!(exec.object_get("ws/p1", &bob()).is_none(), "control: anchor hides ws/p1 from bob");
            assert!(exec.object_get("ws/p1", &alice()).is_some(), "control: the owner reads");

            fs.fail_get_attrs("ws");
            let anon = Principal::anonymous();
            for who in [&bob(), &anon] {
                assert!(
                    exec.object_get("ws/p1", who).is_none(),
                    "{:?}: an unreadable ancestor must deny, not serve the public default",
                    who.subject
                );
                assert!(
                    exec.ctx.object_get_at("ws/p1", "body", who).is_none(),
                    "{:?}: get-at must fail closed too",
                    who.subject
                );
                assert!(
                    !exec.ctx.object_directly_readable("ws/p1", who),
                    "{:?}: the read-set / event disclosure filter must fail closed too",
                    who.subject
                );
            }
            // The intercept fired (the walk really hit the injected error) ...
            assert!(fs.injected() > 0, "the injected ancestor fault was never exercised");
            // ... and the fault is scoped: an object that does not walk through `ws` is untouched.
            assert!(exec.object_get("other/x1", &bob()).is_some(), "an unrelated tree still reads");

            // Healed: governance resumes exactly as before (the fault was transient).
            fs.heal();
            assert!(exec.object_get("ws/p1", &bob()).is_none());
            assert!(exec.object_get("ws/p1", &alice()).is_some());
        }
        /// Creation under an unreadable anchor must be refused (not admitted as
        /// "ungoverned"), and nothing may be stored. RED today: `check_creation_gate`
        /// sees no anchor and admits the first write.
        fn issue_205_ancestor_get_attrs_error_refuses_creation_under_the_anchor() {
            let (exec, fs) = exec_inherit_faulty();
            fs.fail_get_attrs("ws");
            let mut a = BTreeMap::new();
            a.insert("body".to_string(), serde_json::Value::from("sneak".to_string()));
            let r = exec.object_put("ws/new1", &bob(), a, None);
            assert!(r.is_err(), "a create under an unresolvable anchor must be refused, got {r:?}");
            assert!(fs.injected() > 0, "the injected ancestor fault was never exercised");
            fs.heal();
            assert!(
                exec.ctx.store.get_attrs("ws/new1").unwrap().is_empty(),
                "the refused create must leave nothing behind"
            );
        }
        crate::tests::test_support::run_cases!(
            f10_inherited_value_requires_read_on_the_ancestor,
            issue_205_ancestor_get_attrs_error_denies_reads_instead_of_defaulting_public,
            issue_205_ancestor_get_attrs_error_refuses_creation_under_the_anchor,
        );
    }

    #[test]
    fn issue_205_cases() {
        /// The manage-tightening gate must not read "cannot tell whether an anchor
        /// governs" as "no anchor". A write
        /// of the child's `$policy` by its own owner (not the anchor's) is refused while the anchor
        /// that would forbid it is unreadable.
        fn issue_205_ancestor_get_attrs_error_refuses_a_descendant_policy_rewrite() {
            let (exec, fs) = exec_inherit_faulty();
            fs.fail_get_attrs("ws");
            let r = exec.ctx.authorize_policy_write("ws/p1", &exec.ctx.store.get_attrs("ws/p1").unwrap(), &alice());
            assert!(r.is_err(), "unresolvable governance must not read as 'ungoverned', got {r:?}");
            let mut open = BTreeMap::new();
            open.insert(
                "$policy".to_string(),
                serde_json::Value::from(policy_json(false, &["public"], &["owner"], &["owner"])),
            );
            let r = exec.object_put("ws/p1", &alice(), open, None);
            assert!(r.is_err(), "un-privating a child under an unreadable anchor must be refused, got {r:?}");
            assert!(fs.injected() > 0, "the injected ancestor fault was never exercised");
            fs.heal();
            assert!(
                !exec.ctx.store.get_attrs("ws/p1").unwrap().contains_key("$policy"),
                "the refused rewrite must not have stored a $policy"
            );
            assert!(exec.object_get("ws/p1", &bob()).is_none(), "the child is still governed by the anchor");
        }
        /// A MALFORMED ancestor `$policy` is "cannot complete the evaluation", never
        /// "not an anchor" (the fallible `readers:` twin already treats it so). RED today:
        /// `object_policy_marked_inherit` is false for garbage, the walk skips it, and the
        /// descendant is served the public default.
        fn issue_205_malformed_ancestor_policy_denies_the_descendant_read() {
            let exec = exec_inherit();
            seed(&exec, "ws", "alice", &[("$policy", "{not json")]);
            seed(&exec, "ws/p1", "alice", &[("body", "SECRET")]);
            assert!(
                exec.object_get("ws/p1", &bob()).is_none(),
                "an unparseable anchor record must deny, not fall through to read=[public]"
            );
        }
        /// An object's OWN unparseable `$policy` must deny too (triage-B: today it maps
        /// to `ObjectPolicy::default()`, i.e. world-readable). Feature-independent.
        fn issue_205_malformed_own_policy_denies_the_read_instead_of_defaulting_public() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor"); // inheritance OFF
            seed(&exec, "doc/1", "alice", &[("$policy", "{not json"), ("body", "SECRET")]);
            assert!(
                exec.object_get("doc/1", &bob()).is_none(),
                "an unparseable own $policy must deny a stranger, not default to read=[public]"
            );
        }
        crate::tests::test_support::run_cases!(
            issue_205_ancestor_get_attrs_error_refuses_a_descendant_policy_rewrite,
            issue_205_malformed_ancestor_policy_denies_the_descendant_read,
            issue_205_malformed_own_policy_denies_the_read_instead_of_defaulting_public,
        );
    }

    // ---- ADR-0200: who manages a nested anchor's `$policy` ----

    /// May `who` set (and so read back) the `$policy` of the stored object at `path`?
    fn may_manage(exec: &WasmtimeExecutor, path: &str, who: &Principal) -> bool {
        let own = exec.ctx.store.get_attrs(path).expect("attrs");
        exec.ctx.may_set_policy(path, &own, who).expect("decision")
    }

    fn marked() -> String {
        policy_json(true, &["public"], &["owner"], &["owner"])
    }

    #[test]
    fn may_set_policy_matrix_cases() {
        /// No anchor above: the object's own owner, and a creating write is its creator's.
        fn ungoverned_is_the_objects_own_owner() {
            let exec = exec_inherit();
            seed(&exec, "solo", "alice", &[("k", "v")]);
            assert!(may_manage(&exec, "solo", &alice()));
            assert!(!may_manage(&exec, "solo", &bob()));
            let creating = crate::store::Attrs::new();
            assert!(exec.ctx.may_set_policy("fresh/new", &creating, &bob()).unwrap());
        }
        /// Under a marked anchor a descendant's policy is the anchor owner's, not its own owner's.
        fn governed_unmarked_is_the_anchors_owner() {
            let exec = exec_inherit();
            seed(&exec, "ws", "alice", &[("$policy", &marked())]);
            seed(&exec, "ws/p1", "bob", &[("k", "v")]);
            assert!(may_manage(&exec, "ws/p1", &alice()));
            assert!(!may_manage(&exec, "ws/p1", &bob()));
            let creating = crate::store::Attrs::new();
            assert!(exec.ctx.may_set_policy("ws/new", &creating, &alice()).unwrap());
            assert!(!exec.ctx.may_set_policy("ws/new", &creating, &bob()).unwrap());
        }
        /// A nested anchor owned by the outer owner too: that one principal.
        fn nested_same_owner_is_that_owner() {
            let exec = exec_inherit();
            seed(&exec, "ws", "alice", &[("$policy", &marked())]);
            seed(&exec, "ws/team", "alice", &[("$policy", &marked())]);
            assert!(may_manage(&exec, "ws/team", &alice()));
            assert!(!may_manage(&exec, "ws/team", &bob()));
        }
        /// A nested anchor with a different owner: the outer owner alone.
        fn nested_different_owner_is_the_outer_owner_alone() {
            let exec = exec_inherit();
            seed(&exec, "ws", "alice", &[("$policy", &marked())]);
            seed(&exec, "ws/agent", "bob", &[("$policy", &marked())]);
            assert!(may_manage(&exec, "ws/agent", &alice()), "the outer owner manages the nested anchor");
            assert!(!may_manage(&exec, "ws/agent", &bob()), "its own owner does not");
            assert!(!may_manage(&exec, "ws/agent", &carol()), "a third party does not");
        }
        /// ws (alice) / ws/agent (bob, marked) / ws/agent/c1 (alice, marked): each level is managed
        /// by the owner of the anchor directly above it.
        fn three_levels_each_managed_by_the_anchor_above() {
            let exec = exec_inherit();
            seed(&exec, "ws", "alice", &[("$policy", &marked())]);
            seed(&exec, "ws/agent", "bob", &[("$policy", &marked())]);
            seed(&exec, "ws/agent/c1", "alice", &[("$policy", &marked())]);
            assert!(may_manage(&exec, "ws/agent", &alice()), "alice manages agent");
            assert!(may_manage(&exec, "ws/agent/c1", &bob()), "the agent manages c1");
            assert!(!may_manage(&exec, "ws/agent/c1", &alice()), "c1's own owner does not");
            assert!(!may_manage(&exec, "ws/agent/c1", &carol()), "a third party does not");
        }
        /// With inheritance off no anchor is walked: every object's policy is its own owner's.
        fn flag_off_is_the_objects_own_owner() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            seed(&exec, "ws", "alice", &[("$policy", &marked())]);
            seed(&exec, "ws/agent", "bob", &[("$policy", &marked())]);
            assert!(may_manage(&exec, "ws/agent", &bob()));
            assert!(!may_manage(&exec, "ws/agent", &alice()));
        }
        crate::tests::test_support::run_cases!(
            ungoverned_is_the_objects_own_owner,
            governed_unmarked_is_the_anchors_owner,
            nested_same_owner_is_that_owner,
            nested_different_owner_is_the_outer_owner_alone,
            three_levels_each_managed_by_the_anchor_above,
            flag_off_is_the_objects_own_owner,
        );
    }

    // ---- restact#327: the connector birth rule on the buffered commit paths ----

    #[test]
    fn issue_327_cases() {
        /// A bound `object.set` (non-atomic commit, `persist_object_data`) that would
        /// CREATE an object under the connector prefix is dropped. RED today: only
        /// `write_object_props_held` / `object_put_blob` call `connector_birth_refusal`.
        fn issue_327_bound_set_create_under_the_connector_prefix_is_dropped() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let mut exec = WasmtimeExecutor::new(store).expect("executor");
            exec.set_egress_connector_prefix(Some("ws/{ws}/connectors".to_string()));
            let mk = || verb_owned_by("carol", acl_pdef("pub", PropScope::Instance, Subject::Public, Subject::Public));
            let commit = |path: &str| {
                exec.ctx.registry.insert(path, "edit", mk());
                let dv = mk();
                let mut d = super::load_object_snapshot(&exec.ctx, path, path, &dv, &alice());
                d.instance_attrs.insert("pub".into(), "x".into());
                d.wrote_instance.insert("pub".into());
                super::persist_object_data(&exec.ctx, &d, &alice());
                exec.ctx.store.get_attrs(path).expect("attrs")
            };
            // Control: the same buffered create outside the prefix lands (the harness works).
            let ok = commit("ws/1/plain/new");
            assert_eq!(ok.str_of("pub"), Some("x"), "control create lands: {ok:?}");
            // Under the prefix the birth is refused: nothing stored.
            let born = commit("ws/1/connectors/new");
            assert!(born.is_empty(), "a bound set must not conjure a connector-shaped object: {born:?}");
        }
        /// the birth rule also refuses AT THE CALL (the guest's `set` gets the
        /// error), only for a create, and only after the authorization gates.
        fn issue_327_buffered_set_check_refuses_a_create_under_the_prefix_at_the_call() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let mut exec = WasmtimeExecutor::new(store).expect("executor");
            exec.set_egress_connector_prefix(Some("ws/{ws}/connectors".to_string()));
            let empty = BTreeMap::new();
            let r = exec.ctx.buffered_prop_write_check(
                "ws/1/connectors/new",
                &empty,
                &empty,
                "ws/1/connectors/new",
                &alice(),
                "k",
                true,
            );
            match r {
                Err(Deny::Refused { code, .. }) => assert_eq!(code, "connector-birth-ungoverned"),
                other => panic!("expected a birth refusal, got ok={:?}", other.is_ok()),
            }
            // Outside the prefix, and an UPDATE of an owned object under it, are untouched.
            assert!(exec
                .ctx
                .buffered_prop_write_check("ws/1/plain/new", &empty, &empty, "x", &alice(), "k", true)
                .is_ok());
            let mut owned = BTreeMap::new();
            owned.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
            assert!(exec
                .ctx
                .buffered_prop_write_check("ws/1/connectors/api", &owned, &empty, "x", &alice(), "k", false)
                .is_ok());
        }
        /// creation admission runs BEFORE the birth refusal at the call, so a
        /// creator the governing anchor denies gets that refusal (`not-found` where the anchor
        /// refuses their read as well), never the prefix oracle.
        fn issue_327_anchor_denied_creator_gets_forbidden_not_the_birth_refusal() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let mut exec = WasmtimeExecutor::new(store).expect("executor");
            exec.set_policy_inheritance(true);
            exec.set_egress_connector_prefix(Some("ws/{ws}/connectors".to_string()));
            seed(&exec, "ws/1", "alice", &[("$policy", &policy_json(true, &["owner"], &["owner"], &["owner"]))]);
            let empty = BTreeMap::new();
            let check = |who: &Principal| {
                exec.ctx.buffered_prop_write_check(
                    "ws/1/connectors/new",
                    &empty,
                    &empty,
                    "ws/1/connectors/new",
                    who,
                    "k",
                    true,
                )
            };
            assert!(
                matches!(check(&bob()), Err(Deny::Refused { ref code, .. }) if code == "not-found"),
                "a denied creator must see the anchor's refusal, not the birth rule"
            );
            assert!(matches!(check(&alice()), Err(Deny::Refused { .. })), "admitted creator hits the birth rule");
        }
        crate::tests::test_support::run_cases!(
            issue_327_bound_set_create_under_the_connector_prefix_is_dropped,
            issue_327_buffered_set_check_refuses_a_create_under_the_prefix_at_the_call,
            issue_327_anchor_denied_creator_gets_forbidden_not_the_birth_refusal,
        );
    }

    #[test]
    fn issue_327_atomic_foreign_set_cases() {
        /// The atomic-invocation commit (`persist_atomic`): a FOREIGN `set-at` create under
        /// the prefix discards the WHOLE write set, including the legitimate bound write
        /// beside it.
        fn issue_327_atomic_foreign_set_at_create_under_the_connector_prefix_discards_the_set() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let mut exec = WasmtimeExecutor::new(store).expect("executor");
            exec.set_atomic_invocation(true);
            exec.set_egress_connector_prefix(Some("ws/{ws}/connectors".to_string()));
            let mk = || verb_owned_by("carol", acl_pdef("pub", PropScope::Instance, Subject::Public, Subject::Public));
            let foreign = |attrs: &[(&str, &str)]| super::ForeignBuf {
                stored: BTreeMap::new(),
                attrs: attrs
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .map(|(k, v)| (k, serde_json::Value::from(v)))
                    .collect(),
                wrote: attrs.iter().map(|(k, _)| k.to_string()).collect(),
                pending_create: true,
                ancestry_checked: None,
                deleted: false,
                noted: u64::MAX,
                trail: Default::default(),
            };
            let commit = |bound: &str, foreign_path: &str| {
                exec.ctx.registry.insert(bound, "edit", mk());
                let dv = mk();
                let mut d = super::load_object_snapshot(&exec.ctx, bound, bound, &dv, &alice());
                d.instance_attrs.insert("pub".into(), "x".into());
                d.wrote_instance.insert("pub".into());
                d.foreign.insert(foreign_path.to_string(), foreign(&[("k", "v")]));
                super::persist_object_data(&exec.ctx, &d, &alice());
            };
            // Control: a foreign create outside the prefix commits with the bound write.
            commit("ws/1/bound-ok", "ws/1/plain/new");
            assert!(!exec.ctx.store.get_attrs("ws/1/plain/new").unwrap().is_empty(), "control foreign create lands");
            assert!(!exec.ctx.store.get_attrs("ws/1/bound-ok").unwrap().is_empty(), "control bound write lands");
            // Under the prefix: all-or-nothing discard.
            commit("ws/1/bound-bad", "ws/1/connectors/new");
            assert!(
                exec.ctx.store.get_attrs("ws/1/connectors/new").unwrap().is_empty(),
                "an atomic set-at must not conjure a connector-shaped object"
            );
            assert!(
                exec.ctx.store.get_attrs("ws/1/bound-bad").unwrap().is_empty(),
                "atomic means the whole write set is discarded with it"
            );
        }
        /// The atomic commit of the BOUND object itself under the prefix (a bound `set`
        /// create in atomic mode) is refused the same way.
        fn issue_327_atomic_bound_set_create_under_the_connector_prefix_is_discarded() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let mut exec = WasmtimeExecutor::new(store).expect("executor");
            exec.set_atomic_invocation(true);
            exec.set_egress_connector_prefix(Some("ws/{ws}/connectors".to_string()));
            let mk = || verb_owned_by("carol", acl_pdef("pub", PropScope::Instance, Subject::Public, Subject::Public));
            let path = "ws/1/connectors/new";
            exec.ctx.registry.insert(path, "edit", mk());
            let dv = mk();
            let mut d = super::load_object_snapshot(&exec.ctx, path, path, &dv, &alice());
            d.instance_attrs.insert("pub".into(), "x".into());
            d.wrote_instance.insert("pub".into());
            super::persist_object_data(&exec.ctx, &d, &alice());
            assert!(
                exec.ctx.store.get_attrs(path).unwrap().is_empty(),
                "an atomic bound set must not conjure a connector-shaped object"
            );
        }
        /// Not a birth: an UPDATE under the prefix of an already-governed object still
        /// lands through both buffered commit paths (the rule must not over-block).
        fn issue_327_update_under_the_connector_prefix_is_not_a_birth_on_the_buffered_paths() {
            for atomic in [false, true] {
                let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
                let mut exec = WasmtimeExecutor::new(store).expect("executor");
                exec.set_atomic_invocation(atomic);
                exec.set_egress_connector_prefix(Some("ws/{ws}/connectors".to_string()));
                let path = "ws/1/connectors/api";
                seed(&exec, path, "alice", &[("$policy", &policy_json(false, &["owner"], &["public"], &["owner"]))]);
                let mk =
                    || verb_owned_by("carol", acl_pdef("pub", PropScope::Instance, Subject::Public, Subject::Public));
                exec.ctx.registry.insert(path, "edit", mk());
                let dv = mk();
                let mut d = super::load_object_snapshot(&exec.ctx, path, path, &dv, &alice());
                d.instance_attrs.insert("pub".into(), "x".into());
                d.wrote_instance.insert("pub".into());
                super::persist_object_data(&exec.ctx, &d, &alice());
                let after = exec.ctx.store.get_attrs(path).unwrap();
                assert_eq!(after.str_of("pub"), Some("x"), "atomic={atomic}: {after:?}");
            }
        }
        crate::tests::test_support::run_cases!(
            issue_327_atomic_foreign_set_at_create_under_the_connector_prefix_discards_the_set,
            issue_327_atomic_bound_set_create_under_the_connector_prefix_is_discarded,
            issue_327_update_under_the_connector_prefix_is_not_a_birth_on_the_buffered_paths,
        );
    }

    // ---- restact#205: store-fault records ----

    /// Run `f` under a subscriber that writes every event's formatted message to a buffer
    /// (the llm.rs `with_default` pattern) and return that text.
    fn logged(f: impl FnOnce()) -> String {
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::layer::SubscriberExt as _;
        #[derive(Clone)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Arc::new(Mutex::new(Vec::new()));
        let mk = {
            let buf = buf.clone();
            move || Buf(buf.clone())
        };
        let layer = tracing_subscriber::fmt::layer().with_ansi(false).with_writer(mk);
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), f);
        let bytes = buf.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    // ---- restact#456 (L8): the query loop's log lines never carry the prefix ----

    const PFX_MARKER: &str = "zq-marker-7f3a/";

    /// The commit reload fails AFTER the snapshot read succeeded (the object turns unreadable in
    /// between). Returns the `(target, message)` of every event the commit logged.
    fn commit_reload_fault_events(atomic: bool, shared: bool) -> Vec<(String, String)> {
        use crate::tests::fault_store_tests::FaultStore;
        use tracing_subscriber::layer::SubscriberExt as _;
        let store = FaultStore::new(Arc::new(MemStore::new()));
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        exec.set_atomic_invocation(atomic);
        let scope = if shared { PropScope::Shared } else { PropScope::Instance };
        let dv = verb_owned_by("alice", acl_pdef("pub", scope, Subject::Public, Subject::Public));
        let (path, def) = ("things/f\nx", "defs/{id}");
        // The commit merges a shared value only while a registered definition declares its name.
        if shared {
            exec.ctx.registry.insert(
                def,
                "edit",
                verb_owned_by("alice", acl_pdef("pub", PropScope::Shared, Subject::Public, Subject::Public)),
            );
        }
        let mut d = super::load_object_snapshot(&exec.ctx, path, def, &dv, &alice());
        if shared {
            d.shared_attrs.insert("pub".into(), "x".into());
            d.wrote_shared.insert("pub".into());
        } else {
            d.instance_attrs.insert("pub".into(), "x".into());
            d.wrote_instance.insert("pub".into());
        }
        // `atomic` takes the stripe locks in `persist_atomic` and reads each key once.
        store.fail_get_attrs_nth(if shared { "@shared/defs/{id}" } else { path }, 1);
        let layer = crate::telemetry::test_capture::CaptureLayer::new();
        let sub = tracing_subscriber::registry().with(layer.clone());
        tracing::subscriber::with_default(sub, || {
            let _ = super::persist_object_data_checked(&exec.ctx, &d, &alice(), exec.ctx.atomic_invocation, None);
        });
        assert_eq!(store.injected(), 1, "the commit reload fault must fire");
        layer.events().into_iter().map(|e| (e.target, e.fields.get("message").cloned().unwrap_or_default())).collect()
    }

    #[test]
    fn query_log_store_error_cases() {
        fn query_log_store_error_never_carries_the_prefix() {
            let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
            let store: Arc<dyn VerbStore> = fs.clone();
            let exec = WasmtimeExecutor::new(store).expect("executor");
            fs.fail_query();
            let anon = Principal::anonymous();
            for plane in [TokenPlane::Listing, TokenPlane::Query] {
                let before = fs.injected();
                let text = logged(|| {
                    let _ =
                        exec.ctx.query_objects_capped(plane, PFX_MARKER, None, false, None, 10, None, &anon, 10_000);
                });
                assert!(text.contains("store_error"), "the fault must reach the log line: {text}");
                assert!(fs.injected() > before, "the injected query fault must have fired");
                assert!(!text.contains("zq-marker-7f3a"), "the prefix leaked into the log: {text}");
            }
        }
        fn query_log_scan_cap_hit_never_carries_the_prefix() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            seed_rows(&exec, PFX_MARKER, 5, &["A"]);
            let anon = Principal::anonymous();
            for plane in [TokenPlane::Listing, TokenPlane::Query] {
                let text = logged(|| {
                    let _ = exec.ctx.query_objects_capped(plane, PFX_MARKER, None, false, None, 100, None, &anon, 2);
                });
                assert!(text.contains("scan_cap_hit"), "the cap must fire and log: {text}");
                assert!(!text.contains("zq-marker-7f3a"), "the prefix leaked into the log: {text}");
            }
        }
        /// Log hygiene for the commit-path reload faults: a bound instance path is caller- or
        /// guest-chosen and rides `restact.guest.wasm`; the deployed `@shared/{def}` key rides
        /// `restact.wasm`. Each fault logs one record.
        fn commit_reload_fault_targets_follow_who_chose_the_key() {
            use crate::telemetry::facade::{TARGET_GUEST_WASM, TARGET_WASM};
            for atomic in [false, true] {
                let ev = commit_reload_fault_events(atomic, false);
                assert_eq!(ev.len(), 1, "atomic={atomic} instance: one record: {ev:?}");
                assert_eq!(ev[0].0, TARGET_GUEST_WASM, "atomic={atomic} instance: {ev:?}");
                assert!(ev[0].1.contains("things/f\\x0ax"), "atomic={atomic}: path escaped: {ev:?}");
                let ev = commit_reload_fault_events(atomic, true);
                assert_eq!(ev.len(), 1, "atomic={atomic} shared: one record: {ev:?}");
                let want = if atomic { TARGET_GUEST_WASM } else { TARGET_WASM };
                assert_eq!(ev[0].0, want, "atomic={atomic} shared: {ev:?}");
            }
        }
        crate::tests::test_support::run_cases!(
            query_log_store_error_never_carries_the_prefix,
            query_log_scan_cap_hit_never_carries_the_prefix,
            commit_reload_fault_targets_follow_who_chose_the_key,
        );
    }

    fn anchor_walk_records(text: &str, path: &str) -> usize {
        text.lines().filter(|l| l.contains(&format!("policy anchor walk failed closed for '{path}'"))).count()
    }

    // ---- restact#407 (= #295 M10) + #295 M1/M3/M7/M8/M9: ADR-0112 A1, inherited
    // values are gated at the holding ancestor, never at the inheriting object. ----

    /// An instance-scoped `inherit` declaration with the given ACL.
    fn inh_def(name: &str, read: Vec<Subject>, write: Vec<Subject>) -> PropertyDef {
        PropertyDef {
            name: name.to_string(),
            scope: PropScope::Instance,
            final_: false,
            ty: None,
            default: None,
            inherit: true,
            acl: PropAcl { read, write },
        }
    }

    /// A multi-property [`verb_owned_by`].
    fn verb_with(owner: &str, props: Vec<PropertyDef>) -> DeployedVerb {
        let first = props.first().cloned().expect("at least one property");
        let mut dv = verb_owned_by(owner, first);
        dv.data_properties = props.into_iter().map(Into::into).collect();
        dv
    }

    /// The five holder declarations of [`inh_fixture`].
    fn inh_props() -> Vec<PropertyDef> {
        let own = || vec![Subject::Owner];
        let mut fin = inh_def("fin", vec![Subject::Public], vec![Subject::Public]);
        fin.final_ = true;
        let mut dflt = inh_def("dflt", own(), own());
        dflt.default = Some(serde_json::json!("DEF"));
        vec![
            inh_def("sec", own(), own()),
            inh_def("pub", vec![Subject::Public], own()),
            inh_def("pv", vec![Subject::Prop("reader".into())], own()),
            fin,
            dflt,
        ]
    }

    /// The bound `get` decision on a verb snapshot.
    ///
    /// THE ONE ADAPTER the #407 implementer may edit: when `buffered_prop_read` gains
    /// the `inherited` parameter, change only this body. Every #407 bound-`get`
    /// assertion goes through it.
    fn bound_get(exec: &WasmtimeExecutor, d: &ObjData, who: &Principal, name: &str) -> Option<String> {
        // Resolve inheritance lazily once the invocation's own write makes the object
        // exist, as `HostState::get_value` does.
        let admitted = exec.ctx.bound_read_allowed(&d.object_path, &d.instance_attrs, who, name, d.pending_create);
        if !admitted.expect("no store fault") {
            return None;
        }
        let mut inherited = d.inherited.clone();
        if !d.instance_attrs.is_empty() && !inherited.contains_key(name) {
            if let Some(Some(hv)) = exec
                .ctx
                .inherit_candidate(&d.object_path, &d.instance_attrs, who, name, d.held())
                .expect("no store fault in these fixtures")
            {
                inherited.insert(name.to_string(), hv);
            }
        }
        exec.ctx
            .buffered_prop_read(
                &d.object_path,
                &d.instance_attrs,
                &d.shared_attrs,
                &inherited,
                &d.def_path,
                who,
                name,
                d.pending_create,
            )
            .map(|v| crate::store::value_text(&v))
    }

    fn probe_dv() -> DeployedVerb {
        verb_with("alice", inh_props())
    }

    /// Holder `h` (alice, public read) stores `sec`, `pub`, `pv`, `fin`; `h/c` is owned
    /// by bob and stores neither. `h/new` is absent. Declarations at `h` and `h/{id}`.
    fn inh_fixture() -> WasmtimeExecutor {
        let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
        let exec = WasmtimeExecutor::new(store).expect("executor");
        exec.ctx.registry.insert("h", "decl", verb_with("alice", inh_props()));
        exec.ctx.registry.insert("h/{id}", "probe", probe_dv());
        put_protected(
            &exec,
            "h",
            "alice",
            r#"{"read":["public"]}"#,
            &[("sec", "S3CRET"), ("pub", "OPEN"), ("reader", "alice"), ("pv", "PVSECRET"), ("fin", "HOLDERFIN")],
        );
        put_protected(&exec, "h/c", "bob", r#"{"read":["public"]}"#, &[("x", "1"), ("reader", "bob")]);
        exec
    }

    /// `s407_bound_get_on_existing_child_gates_at_the_holder`: The holder gate on an EXISTING child: `h/c` is bob's and stores only `x`, so bob is
    /// its owner but not the holder's, and the holder's `read:[owner]` members stay out of reach.
    ///
    /// `s539_bound_get_on_absent_object_reads_nothing_inherited`: An absent object (it holds none of its own data) yields no inherited value and no
    /// declared default to a verb's bound `get`, for the creator and for the holder's owner
    /// alike; `get-at` and the data plane say the same (restact#539).
    ///
    /// `s407_data_plane_child_owned_by_reader_does_not_unlock_the_holder`: `h/c` is owned by bob, so `read:[owner]` evaluated against the
    /// child admits him. Alice's reads through bob's child are A1's documented
    /// widening (never more than her direct read of `h`); they are RED today too.
    ///
    /// `s407_shape_and_query_do_not_disclose_holder_gated_members`: shape names and query rows/predicates disclose a holder-gated
    /// member through bob's child (they share the read core with `GET`).
    #[test]
    fn anchor_walk_refusal_logs_cases() {
        /// restact#395: a gate that refuses on an unreadable ancestor writes ONE record carrying the object path.
        fn anchor_walk_refusal_logs_its_path_record_once() {
            let (exec, fs) = exec_inherit_faulty();
            fs.fail_get_attrs("ws");
            let text = logged(|| {
                let r = exec.ctx.check_creation_gate("ws/new1", &BTreeMap::new(), &alice(), false);
                assert!(r.is_err(), "an unreadable ancestor must refuse, got {r:?}");
            });
            assert!(fs.injected() > 0, "the injected ancestor fault was never exercised");
            assert_eq!(anchor_walk_records(&text, "ws/new1"), 1, "log was:\n{text}");
        }
        fn s407_s539_inheritance_read_only_holder_gating() {
            let exec = inh_fixture();
            let dv = probe_dv();

            // Case 1: s407_bound_get_on_existing_child_gates_at_the_holder
            {
                let snap = |who: &Principal| super::load_object_snapshot(&exec.ctx, "h/c", "h/{id}", &dv, who);
                let b = snap(&bob());
                assert_eq!(
                    bound_get(&exec, &b, &bob(), "sec"),
                    None,
                    "[existing_child] bob owns h/c; alice's read:[owner] value must not reach him"
                );
                assert_eq!(
                    bound_get(&exec, &b, &bob(), "pv"),
                    None,
                    "[existing_child] prop:reader names alice on the holder"
                );
                assert_eq!(
                    bound_get(&exec, &b, &bob(), "pub").as_deref(),
                    Some("OPEN"),
                    "[existing_child] vacuity: a public inherited value still reads"
                );
                assert_eq!(
                    bound_get(&exec, &b, &bob(), "dflt").as_deref(),
                    Some("DEF"),
                    "[existing_child] the declared default is gated against the child: bob owns it"
                );
                let a = snap(&alice());
                assert_eq!(bound_get(&exec, &a, &alice(), "sec").as_deref(), Some("S3CRET"));
                assert_eq!(bound_get(&exec, &a, &alice(), "pv").as_deref(), Some("PVSECRET"));
            }

            // Case 2: s539_bound_get_on_absent_object_reads_nothing_inherited
            {
                for who in [bob(), alice()] {
                    let d = super::load_object_snapshot(&exec.ctx, "h/new", "h/{id}", &dv, &who);
                    for name in ["sec", "pub", "pv", "dflt"] {
                        assert_eq!(
                            bound_get(&exec, &d, &who, name),
                            None,
                            "[absent_object] {name}: an absent h/new inherits nothing and has no default"
                        );
                    }
                    assert_eq!(
                        exec.ctx.object_get_at("h/new", "pub", &who),
                        None,
                        "[absent_object] get-at agrees (pin: green before the change)"
                    );
                    assert_eq!(
                        exec.ctx.object_get_at("h/new", "dflt", &who),
                        None,
                        "[absent_object] get-at of a declared default agrees (pin: green before the change)"
                    );
                    assert!(
                        exec.object_get("h/new", &who).is_none(),
                        "[absent_object] the data plane reads the object as absent (pin: green before the change)"
                    );
                }
            }

            // Case 3: s407_data_plane_child_owned_by_reader_does_not_unlock_the_holder
            {
                let b = exec.object_get("h/c", &bob()).expect("bob reads h/c");
                assert!(
                    !b.contains_key("sec"),
                    "[data_plane] owning h/c must not unlock h's read:[owner] value: {b:?}"
                );
                assert!(
                    !b.contains_key("pv"),
                    "[data_plane] reader=bob on the CHILD must not satisfy prop:reader: {b:?}"
                );
                assert_eq!(b.str_of("pub"), Some("OPEN"), "[data_plane] vacuity");
                assert_eq!(exec.ctx.object_get_at("h/c", "sec", &bob()), None);
                assert_eq!(exec.ctx.object_get_at("h/c", "pv", &bob()), None);
                let a = exec.object_get("h/c", &alice()).expect("alice reads h/c");
                assert_eq!(a.str_of("sec"), Some("S3CRET"), "[data_plane] A1 widening, bounded by her read of h");
                assert_eq!(a.str_of("pv"), Some("PVSECRET"));
            }

            // Case 4: s407_shape_and_query_do_not_disclose_holder_gated_members
            {
                let props = exec.ctx.object_shape("h/c", &bob()).properties;
                assert!(
                    !props.iter().any(|p| p == "sec" || p == "pv"),
                    "[shape_and_query] shape(h/c) as bob: {props:?}"
                );
                assert!(
                    props.iter().any(|p| p == "pub"),
                    "[shape_and_query] vacuity: shape names the public member: {props:?}"
                );
                let aprops = exec.ctx.object_shape("h/c", &alice()).properties;
                assert!(aprops.iter().any(|p| p == "sec"), "[shape_and_query] alice's shape includes sec: {aprops:?}");

                let (rows, _) =
                    exec.query_objects_capped("h/", None, false, None, 10, None, &bob(), 10_000).expect("query");
                let row = rows.iter().find(|r| r.path == "h/c").expect("h/c is listed");
                assert!(!row.readable.contains_key("sec") && !row.readable.contains_key("pv"), "{:?}", row.readable);
                assert!(row.readable.contains_key("pub"), "[shape_and_query] vacuity");
                let (hit, _) = exec
                    .query_objects_capped("h/", None, false, Some(("sec", "S3CRET")), 10, None, &bob(), 10_000)
                    .expect("query");
                assert!(
                    hit.is_empty(),
                    "[shape_and_query] a predicate on a holder-gated member must not match for bob: {hit:?}"
                );
                let (hit, _) = exec
                    .query_objects_capped("h/", None, false, Some(("sec", "S3CRET")), 10, None, &alice(), 10_000)
                    .expect("query");
                assert!(hit.iter().any(|r| r.path == "h/c"), "[shape_and_query] alice's predicate matches through h/c");
            }
        }
        /// The invocation's own buffered write makes the object exist: a bound `get` of an
        /// inherited member after the verb's first `set` returns the inherited value
        /// (restact#539, read-your-writes), and the committed object then inherits as usual.
        fn s539_own_write_makes_the_object_exist_for_inheritance() {
            let exec = inh_fixture();
            let dv = probe_dv();
            let mut d = super::load_object_snapshot(&exec.ctx, "h/new", "h/{id}", &dv, &bob());
            assert_eq!(bound_get(&exec, &d, &bob(), "pub"), None, "absent before the write");
            d.instance_attrs.insert("note".into(), "mine".into());
            d.wrote_instance.insert("note".into());
            assert_eq!(
                bound_get(&exec, &d, &bob(), "pub").as_deref(),
                Some("OPEN"),
                "after the verb's own write the object exists and inherits"
            );
            assert_eq!(bound_get(&exec, &d, &bob(), "dflt").as_deref(), Some("DEF"));
            super::persist_object_data(&exec.ctx, &d, &bob());
            let repr = exec.object_get("h/new", &bob()).expect("committed object is readable");
            assert_eq!(repr.str_of("pub"), Some("OPEN"), "the committed object inherits");
            assert_eq!(repr.str_of("note"), Some("mine"));
        }
        crate::tests::test_support::run_cases!(
            anchor_walk_refusal_logs_its_path_record_once,
            s407_s539_inheritance_read_only_holder_gating,
            s539_own_write_makes_the_object_exist_for_inheritance,
        );
    }

    #[test]
    fn s407_attacker_declaration_cases() {
        /// condition 3 of A1: bob owns `h/c` and so may declare there. His
        /// `sec` declaration (`read:[public]`) is more specific at `h/c`, but the holder's
        /// own declaration (`read:[owner]`, alice) still decides what a direct read of `h`
        /// returns.
        fn s407_attacker_declaration_on_own_child_does_not_unlock_the_holder() {
            let exec = inh_fixture();
            let mk = || verb_with("bob", vec![inh_def("sec", vec![Subject::Public], vec![Subject::Owner])]);
            let steal = mk();
            exec.ctx.registry.insert("h/c", "steal", mk());
            let b = exec.object_get("h/c", &bob()).expect("bob reads h/c");
            assert!(!b.contains_key("sec"), "an attacker-chosen ACL at the child must not unlock: {b:?}");
            assert_eq!(exec.ctx.object_get_at("h/c", "sec", &bob()), None);
            let d = super::load_object_snapshot(&exec.ctx, "h/c", "h/c", &steal, &bob());
            assert_eq!(bound_get(&exec, &d, &bob(), "sec"), None, "bound get through the steal verb");
        }
        /// PIN (green on 758ce3b): a member the verb writes becomes the child's own and
        /// reads back under the child's rules; the inherited `pub` is never persisted.
        fn s407_write_then_read_returns_the_own_value_and_never_persists_inherited() {
            let exec = inh_fixture();
            let dv = probe_dv();
            let mut d = super::load_object_snapshot(&exec.ctx, "h/new", "h/{id}", &dv, &bob());
            let r = exec.ctx.buffered_prop_write_check(
                "h/new",
                &d.instance_attrs,
                &d.shared_attrs,
                &d.def_path,
                &bob(),
                "sec",
                d.pending_create,
            );
            assert!(matches!(r, Ok(false)), "the pending creator owns h/new");
            d.instance_attrs.insert("sec".into(), "mine".into());
            d.wrote_instance.insert("sec".into());
            assert_eq!(bound_get(&exec, &d, &bob(), "sec").as_deref(), Some("mine"));
            super::persist_object_data(&exec.ctx, &d, &bob());
            let after = exec.ctx.store.get_attrs("h/new").expect("attrs");
            assert_eq!(after.str_of("sec"), Some("mine"));
            assert_eq!(after.str_of("$owner"), Some("bob"));
            assert!(!after.contains_key("pub"), "an inherited value is never persisted: {after:?}");
        }
        /// the seeded holder value counts as `fin` being set, so a verb's
        /// first write to the child gets `PropertyFinal`; the data plane admits it.
        fn s407_final_inherit_member_is_writable_once_on_a_child() {
            let exec = inh_fixture();
            let dv = probe_dv();
            let d = super::load_object_snapshot(&exec.ctx, "h/c", "h/{id}", &dv, &bob());
            let r = exec.ctx.buffered_prop_write_check(
                "h/c",
                &d.instance_attrs,
                &d.shared_attrs,
                &d.def_path,
                &bob(),
                "fin",
                d.pending_create,
            );
            assert!(matches!(r, Ok(false)), "an inherited value is not the child's own");
            let mut inc = BTreeMap::new();
            inc.insert("fin".to_string(), serde_json::Value::from("v".to_string()));
            assert!(exec.object_put("h/c", &bob(), inc, None).is_ok(), "control: the data plane admits it");
        }
        crate::tests::test_support::run_cases!(
            s407_attacker_declaration_on_own_child_does_not_unlock_the_holder,
            s407_write_then_read_returns_the_own_value_and_never_persists_inherited,
            s407_final_inherit_member_is_writable_once_on_a_child,
        );
    }

    #[test]
    fn s407_refused_holder_falls_cases() {
        /// a refused holder reads as absent and the walk continues. Today
        /// the walk stops at the first readable holder and the ACL is judged at the child.
        fn s407_refused_holder_falls_through_to_the_next_then_the_default() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            exec.ctx.registry.insert(
                "a",
                "decl",
                verb_with("alice", vec![inh_def("sec", vec![Subject::Owner], vec![Subject::Owner])]),
            );
            let pubr = r#"{"read":["public"]}"#;
            put_protected(&exec, "a", "bob", pubr, &[("sec", "OUTER")]);
            put_protected(&exec, "a/m", "alice", pubr, &[("sec", "INNER")]);
            put_protected(&exec, "a/m/x", "carol", pubr, &[("y", "1")]);
            assert_eq!(
                exec.ctx.object_get_at("a/m/x", "sec", &bob()).as_ref().and_then(|v| v.as_str()),
                Some("OUTER"),
                "a/m refuses bob (alice owns it); a, which bob owns, supplies OUTER"
            );
            assert_eq!(
                exec.ctx.object_get_at("a/m/x", "sec", &alice()).as_ref().and_then(|v| v.as_str()),
                Some("INNER")
            );
            assert_eq!(
                exec.ctx.object_get_at("a/m/x", "sec", &carol()),
                None,
                "owning the child a/m/x must not admit carol to either holder"
            );
            let b = exec.object_get("a/m/x", &bob()).expect("bob reads a/m/x");
            assert_eq!(b.str_of("sec"), Some("OUTER"));
            let c = exec.object_get("a/m/x", &carol()).expect("carol reads a/m/x");
            assert!(!c.contains_key("sec"), "{c:?}");
        }
        /// the inherited half of #295 M7: the seeded `editor=bob` lets the
        /// call-time check admit `doc` (`write:[prop:editor]`); the commit then drops it
        /// silently. An inherited value is not a `prop:` source.
        fn s407_inherited_value_is_not_a_prop_source() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            let props = || {
                vec![
                    inh_def("editor", vec![Subject::Public], vec![Subject::Public]),
                    acl_pdef("doc", PropScope::Instance, Subject::Public, Subject::Prop("editor".into())),
                ]
            };
            exec.ctx.registry.insert("h2", "decl", verb_with("carol", props()));
            put_protected(&exec, "h2", "carol", r#"{"read":["public"]}"#, &[("editor", "bob")]);
            put_protected(&exec, "h2/c", "alice", r#"{"read":["public"],"write":["public"]}"#, &[("z", "1")]);
            let dv = verb_with("carol", props());
            let d = super::load_object_snapshot(&exec.ctx, "h2/c", "h2", &dv, &bob());
            let r = exec.ctx.buffered_prop_write_check(
                "h2/c",
                &d.instance_attrs,
                &d.shared_attrs,
                &d.def_path,
                &bob(),
                "doc",
                d.pending_create,
            );
            assert!(
                matches!(r, Err(Deny::PropertyForbidden(_))),
                "editor=bob lives on h2, not on h2/c: the call-time check must refuse"
            );
            let mut inc = BTreeMap::new();
            inc.insert("doc".to_string(), serde_json::Value::from("v".to_string()));
            let r = exec.object_put("h2/c", &bob(), inc, None);
            assert!(matches!(r, Err(InvokeError::PropertyForbidden(_))), "control: the data plane refuses: {r:?}");
        }
        /// #407 on the `set-at-if` compare path: the compare observes the
        /// holder-gated value, so a guess of `sec` succeeds or fails on its truth.
        fn s407_set_at_if_compare_does_not_observe_a_holder_gated_value() {
            let exec = inh_fixture();
            let r = exec.object_set_at_if("h/c", "sec", "v".into(), Some("S3CRET".into()), &bob());
            assert!(
                matches!(r, Err(InvokeError::PreconditionFailed(_))),
                "bob cannot see sec on h/c, so expecting S3CRET must not match: {r:?}"
            );
            let r = exec.object_set_at_if("h/c", "sec", "v".into(), None, &bob());
            assert!(r.is_ok(), "expecting absent matches what bob sees, and he owns h/c: {r:?}");
        }
        crate::tests::test_support::run_cases!(
            s407_refused_holder_falls_through_to_the_next_then_the_default,
            s407_inherited_value_is_not_a_prop_source,
            s407_set_at_if_compare_does_not_observe_a_holder_gated_value,
        );
    }

    #[test]
    fn m295_m7_conditional_commit_cases() {
        /// #295 M7, order dependence: the conditional commit decides each
        /// member against a reload that already holds the members folded before it, so
        /// `doc` (`write:[prop:editor]`) lands whenever HashSet order visits `editor`
        /// first. The data plane decides against the pre-write state, so the commit is refused.
        /// Each fresh `HashSet` has its own random seed, so each iteration is an
        /// independent ~50% coin: 64 of them all falling the safe way is 2^-64, which
        /// makes the RED a certainty.
        fn m295_m7_conditional_commit_is_order_independent() {
            // `editor` sorts AFTER `doc`; `aeditor` sorts BEFORE it. Sorting alone
            // passes the first; only decide-then-fold (A4) passes the second.
            for src in ["editor", "aeditor"] {
                for i in 0..64 {
                    let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
                    let exec = WasmtimeExecutor::new(store).expect("executor");
                    let mk = || {
                        verb_with(
                            "carol",
                            vec![acl_pdef("doc", PropScope::Instance, Subject::Public, Subject::Prop(src.into()))],
                        )
                    };
                    exec.ctx.registry.insert("d7/1", "edit", mk());
                    put_protected(&exec, "d7/1", "alice", r#"{"read":["public"],"write":["public"]}"#, &[]);
                    let mut d = super::load_object_snapshot(&exec.ctx, "d7/1", "d7/1", &mk(), &bob());
                    for (k, v) in [(src, "bob"), ("doc", "x")] {
                        d.instance_attrs.insert(k.into(), v.into());
                        d.wrote_instance.insert(k.into());
                    }
                    let r = super::persist_object_data_checked(&exec.ctx, &d, &bob(), exec.ctx.atomic_invocation, None);
                    assert!(
                        matches!(r, Err(InvokeError::PropertyForbidden(_))),
                        "{src} iteration {i}: doc was admitted by a member written in the SAME commit: {r:?}"
                    );
                    let after = exec.ctx.store.get_attrs("d7/1").expect("attrs");
                    assert!(
                        !after.contains_key(src) && !after.contains_key("doc"),
                        "{src} iteration {i}: a refused commit stores nothing: {after:?}"
                    );
                }
            }
        }
        /// #295 M1c: the conditional commit folds a 600 KB buffered value
        /// into a reload that a concurrent writer grew by another 600 KB, and never
        /// rechecks the size cap.
        fn m295_m1c_conditional_commit_rechecks_the_size_cap() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            put_protected(&exec, "m1/1", "alice", r#"{"read":["public"],"write":["public"]}"#, &[]);
            let dv = verb_with("carol", vec![acl_pdef("pub", PropScope::Instance, Subject::Public, Subject::Public)]);
            let mut d = super::load_object_snapshot(&exec.ctx, "m1/1", "m1/1", &dv, &bob());
            d.instance_attrs.insert("big".into(), serde_json::Value::from("b".repeat(600_000)));
            d.wrote_instance.insert("big".into());
            // The policy is corrupted between the call-time check and the commit.
            let mut cur = exec.ctx.store.get_attrs("m1/1").expect("attrs");
            cur.insert("other".into(), serde_json::Value::from("o".repeat(600_000)));
            exec.ctx.store.put_attrs("m1/1", &cur).expect("concurrent write");
            super::persist_object_data(&exec.ctx, &d, &bob());
            let after = exec.ctx.store.get_attrs("m1/1").expect("attrs");
            assert!(super::check_object_size(&after).is_ok(), "the commit overshot the per-object cap");
            assert!(!after.contains_key("big"), "the write that no longer fits must be dropped");
            assert!(after.contains_key("other"), "the concurrent writer's value is untouched");
        }
        /// restact#182: the create-only check (`If-None-Match: *`) and the write
        /// it guards are ONE critical section under the coordinator's per-object lock.
        ///
        /// Deterministic, no sleeps: the test holds the object's stripe itself, starts the
        /// create-only PUT on another thread, and waits for that PUT to announce (through
        /// the coordinator double's channel) that it has reached `with_locks`. It then
        /// lands a concurrent writer's object directly in the store and releases the
        /// stripe. A check evaluated BEFORE the lock saw the object absent and overwrites
        /// the winner (204); a check inside the lock sees it and refuses (412).
        fn m182_create_only_check_and_write_share_one_critical_section() {
            use crate::coordinator::{Coordinator, InProcessCoordinator};
            use crate::store::RegistrationRecord;
            use crate::sync::LockExt;
            use std::sync::mpsc;
            use std::sync::Mutex;
            use std::time::Duration;

            struct Tap {
                inner: InProcessCoordinator,
                tx: Mutex<mpsc::Sender<Vec<String>>>,
            }
            impl Coordinator for Tap {
                fn lock_for(&self, key: &str) -> Arc<Mutex<()>> {
                    self.inner.lock_for(key)
                }
                fn stripe_of(&self, key: &str) -> usize {
                    self.inner.stripe_of(key)
                }
                fn with_locks(
                    &self,
                    keys: &[&str],
                    body: &mut dyn FnMut() -> Result<(), InvokeError>,
                ) -> Result<(), InvokeError> {
                    let _ = self.tx.lock_safe().send(keys.iter().map(|k| k.to_string()).collect());
                    self.inner.with_locks(keys, body)
                }
                fn claim_schedule(&self, rec: &RegistrationRecord, prev: u64) -> std::io::Result<Option<u64>> {
                    self.inner.claim_schedule(rec, prev)
                }
                fn claim_subscription_fire(&self, sub_id: &str, ev_seq: u64) -> bool {
                    self.inner.claim_subscription_fire(sub_id, ev_seq)
                }
                fn notify_registry_change(&self, route: &str) {
                    self.inner.notify_registry_change(route)
                }
                fn notify_registration_change(&self) {
                    self.inner.notify_registration_change()
                }
            }

            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let (tx, rx) = mpsc::channel();
            let coord = Arc::new(Tap {
                inner: InProcessCoordinator::new(store.clone()).expect("coordinator"),
                tx: Mutex::new(tx),
            });
            let exec = WasmtimeExecutor::with_backends(
                store,
                coord.clone(),
                Arc::new(crate::quota::Quotas::from_env()),
                StoreRole::Worker,
            )
            .expect("executor");
            let path = "co182/interleave";
            let lock = coord.lock_for(path);
            let guard = lock.lock_safe();
            let result = std::thread::scope(|sc| {
                let h = sc.spawn(|| {
                    let mut inc = BTreeMap::new();
                    inc.insert("v".to_string(), serde_json::Value::from("loser".to_string()));
                    exec.object_put(path, &alice(), inc, Some(crate::Preconditions::create_only()))
                });
                // Intercept: the PUT reached the write lock for THIS object (and is now
                // parked on the stripe we hold). A route or lock-key change breaks this
                // loudly instead of letting the test pass vacuously.
                loop {
                    let keys = rx
                        .recv_timeout(Duration::from_secs(30))
                        .expect("intercept: the create-only PUT must reach with_locks");
                    if keys.iter().any(|k| k == path) {
                        break;
                    }
                }
                let mut cur = BTreeMap::new();
                cur.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
                cur.insert("v".to_string(), serde_json::Value::from("winner".to_string()));
                exec.ctx.store.put_attrs(path, &cur).expect("concurrent create");
                drop(guard);
                h.join().expect("create-only thread")
            });
            assert!(
                matches!(result, Err(InvokeError::PreconditionFailed(_))),
                "the check must run under the lock and see the concurrent create: {result:?}"
            );
            let after = exec.ctx.store.get_attrs(path).expect("attrs");
            assert_eq!(after.str_of("v"), Some("winner"), "{after:?}");
        }
        crate::tests::test_support::run_cases!(
            m295_m7_conditional_commit_is_order_independent,
            m295_m1c_conditional_commit_rechecks_the_size_cap,
            m182_create_only_check_and_write_share_one_critical_section,
        );
    }

    #[test]
    fn s450_conditional_commit_rechecks_cases() {
        /// RED (#450): the conditional commit's `@shared/<def>` merge never runs the
        /// per-object size caps: a 600 KB buffered shared value folded into a reload that a
        /// concurrent writer grew by another 600 KB overshoots the 1 MiB cap.
        fn s450_conditional_commit_rechecks_the_size_cap_on_shared_state() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            put_protected(&exec, "m1/1", "alice", r#"{"read":["public"],"write":["public"]}"#, &[]);
            let dv = verb_with("carol", vec![acl_pdef("pub", PropScope::Shared, Subject::Public, Subject::Public)]);
            let mut d = super::load_object_snapshot(&exec.ctx, "m1/1", "m1/1", &dv, &bob());
            // The commit merges a shared value only while a registered definition declares its name.
            exec.ctx.registry.insert(
                "m1/1",
                "edit",
                verb_with("carol", vec![acl_pdef("big", PropScope::Shared, Subject::Public, Subject::Public)]),
            );
            d.shared_attrs.insert("big".into(), serde_json::Value::from("b".repeat(600_000)));
            d.wrote_shared.insert("big".into());
            let mut cur = exec.ctx.store.get_attrs("@shared/m1/1").unwrap_or_default();
            cur.insert("other".into(), serde_json::Value::from("o".repeat(600_000)));
            exec.ctx.store.put_attrs("@shared/m1/1", &cur).expect("concurrent write");
            super::persist_object_data(&exec.ctx, &d, &bob());
            let after = exec.ctx.store.get_attrs("@shared/m1/1").expect("attrs");
            assert!(super::check_object_size(&after).is_ok(), "the shared commit overshot the per-object cap");
            assert!(!after.contains_key("big"), "the write that no longer fits must be dropped");
            assert!(after.contains_key("other"), "the concurrent writer's value is untouched");
        }
        /// restact#784: a buffered tombstone for a reserved name (what a verb's `remove` leaves) is refused
        /// by both commit paths with the capability's error, and nothing from the invocation commits.
        fn vr784_both_commit_paths_refuse_a_reserved_tombstone() {
            for atomic in [false, true] {
                for name in ["$policy", "$owner", "@x"] {
                    let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
                    let mut exec = WasmtimeExecutor::new(store).expect("executor");
                    exec.set_atomic_invocation(atomic);
                    put_protected(&exec, "m1/1", "alice", r#"{"read":["public"],"write":["public"]}"#, &[]);
                    let dv =
                        verb_with("carol", vec![acl_pdef("ip", PropScope::Instance, Subject::Public, Subject::Public)]);
                    let mut d = super::load_object_snapshot(&exec.ctx, "m1/1", "m1/1", &dv, &bob());
                    d.instance_attrs.insert("ip".into(), "i".into());
                    d.wrote_instance.insert("ip".into());
                    // The tombstone: written, absent from the overlay.
                    d.instance_attrs.remove(name);
                    d.wrote_instance.insert(name.into());
                    let before = exec.ctx.store.get_attrs("m1/1").expect("attrs");
                    let r = super::persist_object_data_checked(&exec.ctx, &d, &bob(), exec.ctx.atomic_invocation, None);
                    assert!(
                        matches!(&r, Err(InvokeError::Forbidden(m)) if *m == format!("'{name}' is in a reserved namespace")),
                        "[atomic={atomic}] {name}: {r:?}"
                    );
                    assert_eq!(
                        exec.ctx.store.get_attrs("m1/1").expect("attrs"),
                        before,
                        "[atomic={atomic}] {name}: nothing committed"
                    );
                }
            }
        }
        /// restact#784: an atomic foreign `remove-at` (buffered by `buffer_foreign_remove`, never through the
        /// write core) leaves a reserved tombstone in `d.foreign`; the commit refuses it and stores nothing.
        fn vr784_atomic_commit_refuses_a_reserved_tombstone_in_a_foreign_buffer() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let mut exec = WasmtimeExecutor::new(store).expect("executor");
            exec.set_atomic_invocation(true);
            put_protected(&exec, "m1/1", "alice", r#"{"read":["public"],"write":["public"]}"#, &[]);
            put_protected(&exec, "m1/2", "alice", r#"{"read":["public"],"write":["public"]}"#, &[]);
            let dv = verb_with("carol", vec![acl_pdef("ip", PropScope::Instance, Subject::Public, Subject::Public)]);
            let mut d = super::load_object_snapshot(&exec.ctx, "m1/1", "m1/1", &dv, &bob());
            d.instance_attrs.insert("ip".into(), "i".into());
            d.wrote_instance.insert("ip".into());
            let fstored = exec.ctx.store.get_attrs("m1/2").expect("attrs");
            assert!(fstored.contains_key("$policy"), "control: the foreign object has a policy");
            d.foreign.insert(
                "m1/2".to_string(),
                super::ForeignBuf {
                    stored: fstored.clone(),
                    attrs: BTreeMap::new(),
                    wrote: ["$policy".to_string()].into_iter().collect(),
                    pending_create: false,
                    ancestry_checked: None,
                    deleted: false,
                    noted: u64::MAX,
                    trail: Default::default(),
                },
            );
            let before = exec.ctx.store.get_attrs("m1/1").expect("attrs");
            let r = super::persist_object_data_checked(&exec.ctx, &d, &bob(), exec.ctx.atomic_invocation, None);
            assert!(
                matches!(&r, Err(InvokeError::Forbidden(m)) if m == "'$policy' is in a reserved namespace"),
                "{r:?}"
            );
            assert_eq!(exec.ctx.store.get_attrs("m1/1").expect("attrs"), before, "the bound object is unchanged");
            assert_eq!(exec.ctx.store.get_attrs("m1/2").expect("attrs"), fstored, "the foreign object is unchanged");
        }
        /// A write another call made first discards the atomic commit: the discard is logged, not as a
        /// fault of the host's, the call succeeds (ADR-0046) and nothing of the write set is stored.
        fn a_discarded_atomic_commit_is_logged_and_the_call_succeeds() {
            use tracing_subscriber::layer::SubscriberExt;
            let narrowed = acl_pdef("once", PropScope::Instance, Subject::Public, Subject::Public);
            let shared = acl_pdef("big", PropScope::Shared, Subject::Public, Subject::Public);
            // A policy another call narrowed, and a shared object another call filled.
            for (prop, key) in [(narrowed, "m1/1"), (shared, "@shared/m1/1")] {
                let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
                let mut exec = WasmtimeExecutor::new(store).expect("executor");
                exec.set_atomic_invocation(true);
                put_protected(&exec, "m1/1", "alice", r#"{"read":["public"],"write":["public"]}"#, &[]);
                let name = prop.name.clone();
                let bound_to_shared = key.starts_with('@');
                // The commit merges a shared value only while a registered definition declares its name.
                if bound_to_shared {
                    exec.ctx.registry.insert("m1/1", "edit", verb_with("carol", vec![prop.clone()]));
                }
                let dv = verb_with("carol", vec![prop]);
                let mut d = super::load_object_snapshot(&exec.ctx, "m1/1", "m1/1", &dv, &bob());
                if bound_to_shared {
                    d.shared_attrs.insert(name.clone(), "b".repeat(600_000).into());
                    d.wrote_shared.insert(name.clone());
                } else {
                    d.instance_attrs.insert(name.clone(), "mine".into());
                    d.wrote_instance.insert(name.clone());
                }
                if bound_to_shared {
                    let mut cur = exec.ctx.store.get_attrs(key).unwrap_or_default();
                    cur.insert("other".into(), "o".repeat(600_000).into());
                    exec.ctx.store.put_attrs(key, &cur).expect("concurrent write");
                } else {
                    put_protected(&exec, key, "alice", r#"{"read":["public"],"write":["owner"]}"#, &[]);
                }

                let stored = |k: &str| exec.ctx.store.get_attrs(k).expect("attrs");
                let before = (stored("m1/1"), stored("@shared/m1/1"));

                let logs = crate::telemetry::test_capture::CaptureLayer::new();
                let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()));
                tracing::callsite::rebuild_interest_cache();
                let r = super::persist_object_data_checked(&exec.ctx, &d, &bob(), true, None);
                assert!(r.is_ok(), "{key}: {r:?}");
                assert_eq!((stored("m1/1"), stored("@shared/m1/1")), before, "{key}: the write set was stored");
                let lines: Vec<String> =
                    logs.events().iter().filter_map(|e| e.fields.get("message").cloned()).collect();
                assert!(lines.iter().any(|m| m.contains("commit DISCARDED")), "the refusal ran: {lines:?}");
                assert!(!lines.iter().any(|m| m.contains("could not run a verb")), "{key}: {lines:?}");
            }
        }
        crate::tests::test_support::run_cases!(
            a_discarded_atomic_commit_is_logged_and_the_call_succeeds,
            s450_conditional_commit_rechecks_the_size_cap_on_shared_state,
            vr784_both_commit_paths_refuse_a_reserved_tombstone,
            vr784_atomic_commit_refuses_a_reserved_tombstone_in_a_foreign_buffer,
        );
    }

    #[test]
    fn a_commit_time_claim_cases() {
        /// The ancestor-creation guard's commit-time refusal (restact#292) discards the whole
        /// invocation: the `@shared` scope's buffered writes do not merge either, so a caller who
        /// gets the `409` finds nothing of the invocation stored.
        fn a_commit_time_claim_leaves_the_shared_scope_unmerged() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let mut exec = WasmtimeExecutor::new(store).expect("executor");
            exec.set_ancestry_guard(crate::ancestry_guard::AncestryGuard::Objects);
            put_protected(&exec, "m1/1/c", "alice", r#"{"read":["public"],"write":["public"]}"#, &[]);
            let dv = verb_with(
                "carol",
                vec![
                    acl_pdef("ip", PropScope::Instance, Subject::Public, Subject::Public),
                    acl_pdef("sp", PropScope::Shared, Subject::Public, Subject::Public),
                ],
            );
            let mut d = super::load_object_snapshot(&exec.ctx, "m1/1", "m1/1", &dv, &bob());
            d.instance_attrs.insert("ip".into(), "i".into());
            d.wrote_instance.insert("ip".into());
            // The commit merges a shared value only while a registered definition declares its name.
            exec.ctx.registry.insert(
                "m1/1",
                "edit",
                verb_with("carol", vec![acl_pdef("sp", PropScope::Shared, Subject::Public, Subject::Public)]),
            );
            d.shared_attrs.insert("sp".into(), "s".into());
            d.wrote_shared.insert("sp".into());
            let r = super::persist_object_data_checked(&exec.ctx, &d, &bob(), exec.ctx.atomic_invocation, None);
            assert!(
                matches!(&r, Err(InvokeError::Refused { code, .. }) if code == "ancestor-claim"),
                "the commit's creation is refused: {r:?}"
            );
            assert!(exec.ctx.store.get_attrs("m1/1").expect("attrs").is_empty(), "the refused create stored nothing");
            let shared = exec.ctx.store.get_attrs("@shared/m1/1").unwrap_or_default();
            assert!(!shared.contains_key("sp"), "the shared write must not merge after a claim: {shared:?}");
        }
        /// RED (#450): the same race under `RESTACT_CONSISTENCY=atomic-invocation`:
        /// `persist_atomic`'s shared Pending never runs the caps, so the oversize shared
        /// state is committed.
        fn s450_atomic_commit_rechecks_the_size_cap_on_shared_state() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let mut exec = WasmtimeExecutor::new(store).expect("executor");
            exec.set_atomic_invocation(true);
            put_protected(&exec, "m1/1", "alice", r#"{"read":["public"],"write":["public"]}"#, &[]);
            let dv = verb_with("carol", vec![acl_pdef("pub", PropScope::Shared, Subject::Public, Subject::Public)]);
            let mut d = super::load_object_snapshot(&exec.ctx, "m1/1", "m1/1", &dv, &bob());
            // The commit merges a shared value only while a registered definition declares its name.
            exec.ctx.registry.insert(
                "m1/1",
                "edit",
                verb_with("carol", vec![acl_pdef("big", PropScope::Shared, Subject::Public, Subject::Public)]),
            );
            d.shared_attrs.insert("big".into(), serde_json::Value::from("b".repeat(600_000)));
            d.wrote_shared.insert("big".into());
            let mut cur = exec.ctx.store.get_attrs("@shared/m1/1").unwrap_or_default();
            cur.insert("other".into(), serde_json::Value::from("o".repeat(600_000)));
            exec.ctx.store.put_attrs("@shared/m1/1", &cur).expect("concurrent write");
            super::persist_object_data(&exec.ctx, &d, &bob());
            let after = exec.ctx.store.get_attrs("@shared/m1/1").expect("attrs");
            assert!(super::check_object_size(&after).is_ok(), "the atomic shared commit overshot the per-object cap");
            assert!(!after.contains_key("big"), "the write that no longer fits must be dropped");
        }
        /// PIN (#295 M8): the commit recheck vetoes on the declared ACL ALONE. The object
        /// policy is public-write here, so only the `write:[owner]` ACL against the fresh
        /// `$owner` (alice) can drop bob's buffered write. Mutation check: forcing
        /// `acl_vetoed` to `false` in `persist_object_data` turns this RED.
        fn m295_m8_commit_recheck_vetoes_on_the_declared_acl_alone() {
            let after = i1_commit_declared(
                None,
                ("alice", Some(r#"{"read":["public"],"write":["public"]}"#)),
                Subject::Owner,
                &bob(),
            );
            assert!(!after.contains_key("pub"), "the declared owner-only ACL must veto: {after:?}");
        }
        crate::tests::test_support::run_cases!(
            a_commit_time_claim_leaves_the_shared_scope_unmerged,
            s450_atomic_commit_rechecks_the_size_cap_on_shared_state,
            m295_m8_commit_recheck_vetoes_on_the_declared_acl_alone,
        );
    }

    /// Bob's four reads of `o/c`, for [`oracle_fixture`].
    #[derive(Debug, PartialEq)]
    struct OracleView {
        repr: String,
        repr_pub: Option<String>,
        get_at: Option<String>,
        shape: Vec<String>,
        bound: Option<String>,
    }

    /// Holder `o` stores `pub=OPEN` and (optionally) `blocked`; bob's child `o/c` may
    /// store its own `blocked`; bob declares `pub` (inherit, `steal_read`) at `o/c`.
    /// `blocked` is declared on `o` with `blocked_read`.
    fn oracle_view(
        blocked: Option<&str>,
        blocked_read: Subject,
        child_blocked: Option<&str>,
        steal_read: Vec<Subject>,
    ) -> OracleView {
        let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
        let exec = WasmtimeExecutor::new(store).expect("executor");
        exec.ctx.registry.insert(
            "o",
            "decl",
            verb_with(
                "alice",
                vec![
                    inh_def("pub", vec![Subject::Public], vec![Subject::Owner]),
                    acl_pdef("blocked", PropScope::Instance, blocked_read, Subject::Owner),
                ],
            ),
        );
        let mk = || verb_with("bob", vec![inh_def("pub", steal_read.clone(), vec![Subject::Owner])]);
        let steal = mk();
        exec.ctx.registry.insert("o/c", "steal", mk());
        let mut o_body = vec![("pub", "OPEN")];
        if let Some(b) = blocked {
            o_body.push(("blocked", b));
        }
        put_protected(&exec, "o", "alice", r#"{"read":["public"]}"#, &o_body);
        let mut c_body = vec![("x", "1")];
        if let Some(b) = child_blocked {
            c_body.push(("blocked", b));
        }
        put_protected(&exec, "o/c", "bob", r#"{"read":["public"]}"#, &c_body);
        let repr = exec.object_get("o/c", &bob());
        let d = super::load_object_snapshot(&exec.ctx, "o/c", "o/c", &steal, &bob());
        OracleView {
            repr: format!("{repr:?}"),
            repr_pub: repr.and_then(|m| m.get("pub").map(crate::store::value_text)),
            get_at: exec.ctx.object_get_at("o/c", "pub", &bob()).map(|v| crate::store::value_text(&v)),
            shape: exec.ctx.object_shape("o/c", &bob()).properties,
            bound: bound_get(&exec, &d, &bob(), "pub"),
        }
    }

    fn assert_pub(v: &OracleView, want: Option<&str>, what: &str) {
        assert_eq!(v.repr_pub.as_deref(), want, "{what}: GET representation: {}", v.repr);
        assert_eq!(v.get_at.as_deref(), want, "{what}: get-at");
        assert_eq!(v.shape.iter().any(|p| p == "pub"), want.is_some(), "{what}: shape: {:?}", v.shape);
        assert_eq!(v.bound.as_deref(), want, "{what}: bound get");
    }

    #[test]
    fn m295_m3a_f10_cases() {
        /// PIN (#295 M3a): F10 through the bound `get`. Mutation check: dropping the
        /// `object_read_allowed_checked` clause from the ancestor walk turns this RED.
        fn m295_m3a_f10_through_the_bound_get() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            let mut pd = acl_pdef("x", PropScope::Instance, Subject::Public, Subject::Public);
            pd.inherit = true;
            exec.ctx.registry.insert("a", "decl", verb_owned_by("alice", pd.clone()));
            put_protected(&exec, "a", "alice", r#"{"read":["owner"]}"#, &[("x", "ancestor-secret")]);
            put_protected(&exec, "a/b", "bob", r#"{"read":["public"]}"#, &[("note", "n")]);
            let dv = verb_owned_by("alice", pd);
            let c = super::load_object_snapshot(&exec.ctx, "a/b", "a", &dv, &carol());
            assert_eq!(bound_get(&exec, &c, &carol(), "x"), None, "carol cannot read the ancestor");
            let a = super::load_object_snapshot(&exec.ctx, "a/b", "a", &dv, &alice());
            assert_eq!(bound_get(&exec, &a, &alice(), "x").as_deref(), Some("ancestor-secret"));
        }
        /// Case (a): the oracle. `prop:blocked` names a member bob cannot read on `o`
        /// (`read:[owner]`), so it must not match, whether or not `blocked` equals bob.
        /// PIN on 758ce3b: main resolves `prop:` against the child, which stores no
        /// `blocked`. The case exists to catch an UNFILTERED condition 2 (resolving
        /// against the holder without the may-read filter); the implementer proves it
        /// with the mutation in brief-impl step 2.
        /// Case (b): the child's own `blocked=bob` must play no part.
        /// main matches `prop:blocked` against the child's attributes.
        /// Case (c): the positive control: with `blocked` readable by bob, the match
        /// follows the HOLDER's value (main resolves against the child).
        /// Case (d): hidden versus absent under an OR-list is indistinguishable. PIN on
        /// 758ce3b: it catches an implementation that refuses the whole ACL whenever a
        /// named member is hidden, which would drop `pub` in the hidden run only and so
        /// leak whether `blocked` exists on the holder.
        fn s407_condition_2_prop_matcher_is_no_oracle_on_the_holder() {
            let steal = || vec![Subject::Prop("blocked".into())];
            // (a)
            let hit = oracle_view(Some("bob"), Subject::Owner, None, steal());
            let miss = oracle_view(Some("carol"), Subject::Owner, None, steal());
            assert_eq!(hit, miss, "(a) bob's views must not depend on a member he cannot read");
            assert_pub(&hit, None, "(a)");
            // (b)
            let hit = oracle_view(Some("bob"), Subject::Owner, Some("bob"), steal());
            let miss = oracle_view(Some("carol"), Subject::Owner, Some("bob"), steal());
            assert_pub(&hit, None, "(b) child attributes play no part");
            assert_eq!(hit.repr, miss.repr, "(b)");
            assert_pub(&miss, None, "(b) other run");
            // (c)
            let hit = oracle_view(Some("bob"), Subject::Public, None, steal());
            assert_pub(&hit, Some("OPEN"), "(c) blocked=bob on the holder, readable");
            let miss = oracle_view(Some("carol"), Subject::Public, None, steal());
            assert_pub(&miss, None, "(c) blocked=carol on the holder");
            // (d)
            let or_list = || vec![Subject::Sub("bob".into()), Subject::Prop("blocked".into())];
            let hidden = oracle_view(Some("carol"), Subject::Owner, None, or_list());
            let none = oracle_view(None, Subject::Owner, None, or_list());
            assert_eq!(hidden, none, "(d) hidden and absent must be indistinguishable");
            assert_pub(&hidden, Some("OPEN"), "(d) sub:bob matches");
        }
        /// PIN on 758ce3b (main evaluates the child's declaration, which is what narrows).
        /// A stricter declaration at the child narrows the holder's public member. An
        /// implementation that checks only conditions 1 and 3 gives bob `OV`. Mutation
        /// check, for the implementer once condition 2 exists: drop condition 2 from the
        /// walk, confirm RED, revert.
        fn s407_condition_2_narrows_when_the_childs_declaration_is_stricter() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let exec = WasmtimeExecutor::new(store).expect("executor");
            exec.ctx.registry.insert(
                "h3",
                "decl",
                verb_with("alice", vec![inh_def("open", vec![Subject::Public], vec![Subject::Owner])]),
            );
            let mk =
                || verb_with("alice", vec![inh_def("open", vec![Subject::Sub("carol".into())], vec![Subject::Owner])]);
            let tight = mk();
            exec.ctx.registry.insert("h3/{id}", "tight", mk());
            put_protected(&exec, "h3", "alice", r#"{"read":["public"]}"#, &[("open", "OV")]);
            put_protected(&exec, "h3/c", "alice", r#"{"read":["public"]}"#, &[("x", "1")]);
            let b = exec.object_get("h3/c", &bob()).expect("bob reads h3/c");
            assert!(!b.contains_key("open"), "{b:?}");
            assert_eq!(exec.ctx.object_get_at("h3/c", "open", &bob()), None);
            let d = super::load_object_snapshot(&exec.ctx, "h3/c", "h3/{id}", &tight, &bob());
            assert_eq!(bound_get(&exec, &d, &bob(), "open"), None);
            let c = exec.object_get("h3/c", &carol()).expect("carol reads h3/c");
            assert_eq!(c.str_of("open"), Some("OV"));
            assert_eq!(exec.ctx.object_get_at("h3/c", "open", &carol()).as_ref().and_then(|v| v.as_str()), Some("OV"));
            let d = super::load_object_snapshot(&exec.ctx, "h3/c", "h3/{id}", &tight, &carol());
            assert_eq!(bound_get(&exec, &d, &carol(), "open").as_deref(), Some("OV"));
        }
        crate::tests::test_support::run_cases!(
            m295_m3a_f10_through_the_bound_get,
            s407_condition_2_prop_matcher_is_no_oracle_on_the_holder,
            s407_condition_2_narrows_when_the_childs_declaration_is_stricter,
        );
    }

    // ---- an object whose own governing policy cannot be resolved: every write path answers unavailable ----

    /// The own `$policy` a store edit can leave behind: a string that is not a policy document.
    const UNPARSEABLE_POLICY: &str = r#"{"read":["public"],"deny":[]}"#;

    /// Seed `path` with one of the two corrupt shapes: a non-string `$owner`, or a string `$owner`
    /// with an unparseable own `$policy`.
    fn seed_unresolvable(exec: &WasmtimeExecutor, path: &str, bad_owner: bool) {
        let mut attrs = BTreeMap::new();
        if bad_owner {
            attrs.insert("$owner".to_string(), serde_json::json!(7));
        } else {
            attrs.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
            attrs.insert("$policy".to_string(), serde_json::Value::from(UNPARSEABLE_POLICY.to_string()));
        }
        attrs.insert("k".to_string(), serde_json::Value::from("v".to_string()));
        exec.ctx.store.put_attrs(path, &attrs).expect("seed");
    }

    /// An existing object with no `$owner` member and an unparseable own `$policy`.
    fn seed_ownerless_unresolvable(exec: &WasmtimeExecutor, path: &str) {
        let mut attrs = BTreeMap::new();
        attrs.insert("$policy".to_string(), serde_json::Value::from(UNPARSEABLE_POLICY.to_string()));
        attrs.insert("k".to_string(), serde_json::Value::from("v".to_string()));
        exec.ctx.store.put_attrs(path, &attrs).expect("seed");
    }

    fn plain_exec() -> WasmtimeExecutor {
        let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
        WasmtimeExecutor::new(store).expect("executor")
    }

    /// `unresolvable_policy_json_put_is_unavailable`: Control: the JSON write on the same corrupt object is already unavailable.
    ///
    /// `blob_put_on_a_reserved_delegation_path_is_forbidden`: The delegation paths are reserved on every write route, the blob PUT included.
    ///
    /// `bound_write_on_an_unresolvable_policy_is_unavailable`: A bound `set` or `remove` (both decide through the buffered write check) is `unavailable` at the
    /// call for the owner and for a stranger, not `not-found` / `forbidden`.
    ///
    /// `ownerless_unresolvable_policy_json_put_is_unavailable`: Control: the JSON write of an ownerless object with an unparseable own `$policy` is already unavailable.
    ///
    /// `bound_write_on_an_ownerless_unresolvable_policy_is_unavailable`: A bound `set` or `remove` on an ownerless object with an unparseable own `$policy` is `unavailable`
    /// at the call.
    ///
    /// `bound_write_stateless_refusals_answer_before_an_unresolvable_policy`: The state-independent refusals of a bound write answer before the unresolvable-policy check, as the
    /// JSON write core orders them: a reserved name, a reserved delegation path, and another verb's shared
    /// state are `forbidden` on a corrupt object, not `unavailable`.
    ///
    /// `set_at_stateless_refusals_answer_before_an_unresolvable_policy`: Control: `set-at` answers its stateless refusals before the unresolvable-policy check.
    ///
    /// `blob_put_pending_on_a_reserved_path_is_forbidden`: A blob PUT on a reserved delegation path is `forbidden` through the pending entry the verb tier
    /// uses, even when the stored record at that path is corrupt.
    ///
    /// `bound_write_of_a_declared_member_on_an_unresolvable_policy_is_unavailable`: A bound set or remove of a DECLARED instance-scope member on an object whose governing policy
    /// cannot be resolved is `unavailable` at the call, as an undeclared name is.
    #[test]
    fn m295_m3c_set_cases() {
        /// PIN (#295 M3c): a declared `write:[public]` must not admit, through `set-at-if`,
        /// someone `$policy.write` refuses. The compare is passed the value bob observes so
        /// the CAS passes and the write gate decides. Mutation check: skip the
        /// `check_object_write` call when the precondition is `Cas` and confirm RED.
        fn m295_m3c_set_at_if_declared_public_write_does_not_widen_object_policy() {
            let exec = narrow_fixture("carol", Subject::Public, Subject::Public, None, &[("pub", "orig")]);
            let r = exec.object_set_at_if("doc/1", "pub", "x".into(), Some("orig".into()), &bob());
            assert!(matches!(r, Err(InvokeError::Forbidden(_))), "{r:?}");
            assert_eq!(
                exec.ctx.object_get_at("doc/1", "pub", &alice()).as_ref().and_then(|v| v.as_str()),
                Some("orig")
            );
            let exec = narrow_fixture("carol", Subject::Public, Subject::Public, None, &[]);
            let r = exec.object_set_at_if("doc/1", "pub", "x".into(), None, &bob());
            assert!(matches!(r, Err(InvokeError::Forbidden(_))), "{r:?}");
            assert!(!exec.ctx.store.get_attrs("doc/1").unwrap().contains_key("pub"));
        }
        /// `blob_put_on_a_non_string_owner_is_unavailable`: A blob PUT on an object whose `$owner` is not a string is unavailable, never a landed write.
        ///
        /// `blob_put_on_an_unparseable_own_policy_is_unavailable`: A blob PUT on an owned object with an unparseable own `$policy` is unavailable for the owner
        /// and for a stranger alike.
        ///
        /// `blob_put_on_an_ownerless_unresolvable_policy_is_unavailable`: A blob PUT on an ownerless object with an unparseable own `$policy` is unavailable, never a landed write.
        ///
        /// `shared_state_write_succeeds_when_the_bound_policy_is_unresolvable`: A verb's own shared state is written and removed through the same check, and never consults the bound
        /// object's policy, so a corrupt instance does not refuse it.
        fn unresolvable_policy_write_and_stateless_refusal_matrix() {
            let exec = plain_exec();
            let seed_shape = |path: &str, shape: &str| match shape {
                "bad-owner" => seed_unresolvable(&exec, path, true),
                "bad-policy" => seed_unresolvable(&exec, path, false),
                _ => seed_ownerless_unresolvable(&exec, path),
            };

            // 1. JSON PUT & blob PUT on bad-owner, bad-policy, and ownerless corrupt objects.
            for shape in ["bad-owner", "bad-policy", "ownerless"] {
                let path = format!("media/{shape}");
                seed_shape(&path, shape);
                let before = exec.ctx.store.get_attrs(&path).unwrap();
                let mut body = BTreeMap::new();
                body.insert("k".to_string(), serde_json::Value::from("w".to_string()));
                let r = exec.object_put(&path, &bob(), body, None);
                assert!(matches!(r, Err(InvokeError::Unavailable(_))), "[json_put {shape}] {r:?}");
                for who in [alice(), bob()] {
                    let r = exec.object_put_blob(&path, &who, "image/png", b"PNG".to_vec(), None);
                    assert!(
                        matches!(r, Err(InvokeError::Unavailable(_))),
                        "[blob_put {shape} {:?}] {r:?}",
                        who.subject
                    );
                    assert!(
                        !exec.ctx.store.get_attrs(&path).unwrap().contains_key("$blob"),
                        "[blob_put {shape}] no blob ref"
                    );
                    assert_eq!(exec.ctx.store.get_attrs(&path).unwrap(), before, "[blob_put {shape}] nothing may land");
                }
            }

            // 2. Blob PUT on reserved delegation paths (clean store) is forbidden.
            for path in ["tokens/grants/a/b", "tokens/exchange/a/b"] {
                let r = exec.object_put_blob(path, &alice(), "image/png", b"PNG".to_vec(), None);
                assert!(matches!(r, Err(InvokeError::Forbidden(_))), "[reserved_blob {path}] {r:?}");
                assert!(exec.ctx.store.get_attrs(path).unwrap().is_empty(), "[reserved_blob {path}] nothing created");
            }

            // 3. Bound writes (undeclared) on bad-owner, bad-policy, ownerless -> unavailable.
            for shape in ["bad-owner", "bad-policy", "ownerless"] {
                seed_shape("ws/undecl", shape);
                let instance = exec.ctx.store.get_attrs("ws/undecl").expect("attrs");
                for who in [alice(), bob()] {
                    let r = exec.ctx.buffered_prop_write_check(
                        "ws/undecl",
                        &instance,
                        &BTreeMap::new(),
                        "ws/undecl",
                        &who,
                        "x",
                        false,
                    );
                    assert!(
                        matches!(&r, Err(Deny::Refused { code, .. }) if code == "unavailable"),
                        "[bound_undecl {shape} {:?}] not unavailable (ok={})",
                        who.subject,
                        r.is_ok()
                    );
                }
            }

            // 4. Shared state write succeeds even when bound policy is unresolvable; declared instance member is unavailable.
            exec.ctx.registry.insert(
                "ws/shared",
                "decl",
                verb_with("alice", vec![acl_pdef("sp", PropScope::Shared, Subject::Public, Subject::Public)]),
            );
            exec.ctx.registry.insert(
                "ws/decl",
                "decl",
                verb_with("alice", vec![acl_pdef("dm", PropScope::Instance, Subject::Public, Subject::Public)]),
            );
            for shape in ["bad-owner", "bad-policy", "ownerless"] {
                seed_shape("ws/shared", shape);
                let inst_s = exec.ctx.store.get_attrs("ws/shared").expect("attrs");
                seed_shape("ws/decl", shape);
                let inst_d = exec.ctx.store.get_attrs("ws/decl").expect("attrs");
                for who in [alice(), bob()] {
                    let rs = exec.ctx.buffered_prop_write_check(
                        "ws/shared",
                        &inst_s,
                        &BTreeMap::new(),
                        "ws/shared",
                        &who,
                        "sp",
                        false,
                    );
                    assert!(
                        matches!(rs, Ok(true)),
                        "[shared_state {shape} {:?}] must stay writable (ok={})",
                        who.subject,
                        rs.is_ok()
                    );
                    let rd = exec.ctx.buffered_prop_write_check(
                        "ws/decl",
                        &inst_d,
                        &BTreeMap::new(),
                        "ws/decl",
                        &who,
                        "dm",
                        false,
                    );
                    assert!(
                        matches!(&rd, Err(Deny::Refused { code, .. }) if code == "unavailable"),
                        "[declared_member {shape} {:?}] not unavailable (ok={})",
                        who.subject,
                        rd.is_ok()
                    );
                }
            }

            // 5. Stateless refusals answer before unresolvable-policy check (bound write, set-at, blob pending).
            exec.ctx.registry.insert(
                "ws/b",
                "decl",
                verb_with("alice", vec![acl_pdef("sp", PropScope::Shared, Subject::Public, Subject::Public)]),
            );
            for shape in ["bad-owner", "bad-policy", "ownerless"] {
                let cases = [
                    ("a reserved name", "ws/a", "ws/a", "$owner"),
                    ("a reserved delegation path", "tokens/grants/a/b", "tokens/grants/a/b", "x"),
                    ("another verb's shared state", "ws/b", "ws/other", "sp"),
                ];
                for (label, object_path, def_path, name) in cases {
                    seed_shape(object_path, shape);
                    let instance = exec.ctx.store.get_attrs(object_path).expect("attrs");
                    let r = exec.ctx.buffered_prop_write_check(
                        object_path,
                        &instance,
                        &BTreeMap::new(),
                        def_path,
                        &bob(),
                        name,
                        false,
                    );
                    assert!(
                        matches!(r, Err(Deny::Forbidden(_))),
                        "[stateless {shape}] {label}: not forbidden (got {})",
                        match &r {
                            Ok(_) => "ok".to_string(),
                            Err(Deny::Refused { code, .. }) => code.clone(),
                            Err(_) => "other".to_string(),
                        }
                    );
                }
            }

            // set-at stateless refusals & blob-put-pending on corrupt reserved path
            seed_unresolvable(&exec, "ws/setat", false);
            let r = exec.ctx.object_set_at("ws/setat", "$owner", serde_json::json!("x"), &bob(), 0);
            assert!(matches!(r, Err(InvokeError::Forbidden(_))), "[set_at] reserved name: {r:?}");
            seed_unresolvable(&exec, "tokens/grants/a/b", false);
            let r = exec.ctx.object_set_at("tokens/grants/a/b", "k", serde_json::json!("x"), &bob(), 0);
            assert!(matches!(r, Err(InvokeError::Forbidden(_))), "[set_at] reserved path: {r:?}");
            let r = exec.ctx.object_set_at("ws/setat", "k", serde_json::json!("x"), &bob(), 0);
            assert!(matches!(r, Err(InvokeError::Unavailable(_))), "[set_at] instance write stays unavailable: {r:?}");
            let r = exec.ctx.object_put_blob_pending(
                "tokens/grants/a/b",
                &bob(),
                "image/png",
                b"PNG".to_vec(),
                None,
                CreateOrigin::VerbFrame,
                0,
                &no_inflight,
            );
            assert!(matches!(r, Err(InvokeError::Forbidden(_))), "[blob_pending] {r:?}");
        }
        /// A secrets-mount PUT on an object with an unresolvable own policy is unavailable.
        fn secret_seal_on_an_unresolvable_policy_is_unavailable() {
            let (exec, _backend) = exec_secrets();
            for bad_owner in [true, false] {
                seed_unresolvable(&exec, MOUNT_PATH, bad_owner);
                let r = seal_core(&exec, &bob(), MOUNT_PATH, b"v1");
                assert!(matches!(r, Err(InvokeError::Unavailable(_))), "[bad_owner={bad_owner}] {r:?}");
            }
        }
        crate::tests::test_support::run_cases!(
            m295_m3c_set_at_if_declared_public_write_does_not_widen_object_policy,
            unresolvable_policy_write_and_stateless_refusal_matrix,
            secret_seal_on_an_unresolvable_policy_is_unavailable,
        );
    }

    #[test]
    fn non_atomic_commit_cases() {
        /// The non-atomic commit must not swallow a write whose governing policy cannot be resolved: the
        /// invocation reports `Unavailable` and the stored object is untouched. (A merely narrowed policy
        /// still drops the racing write silently; only the unresolvable case is a fault.)
        ///
        /// `non_atomic_commit_on_an_ownerless_unresolvable_policy_reports_unavailable`: The non-atomic commit of an ownerless object whose policy became unresolvable reports `Unavailable`
        /// and commits nothing.
        fn non_atomic_commit_on_an_unresolvable_policy_reports_unavailable() {
            let exec = plain_exec();
            for (path, owned) in [("m1/1", true), ("m2/1", false)] {
                if owned {
                    put_protected(&exec, path, "alice", r#"{"read":["public"],"write":["public"]}"#, &[]);
                } else {
                    let mut attrs = BTreeMap::new();
                    attrs.insert("k".to_string(), serde_json::Value::from("v".to_string()));
                    exec.ctx.store.put_attrs(path, &attrs).expect("seed");
                }
                let dv =
                    verb_with("carol", vec![acl_pdef("ip", PropScope::Instance, Subject::Public, Subject::Public)]);
                let mut d = super::load_object_snapshot(&exec.ctx, path, path, &dv, &bob());
                d.instance_attrs.insert("ip".into(), "i".into());
                d.wrote_instance.insert("ip".into());
                let mut cur = exec.ctx.store.get_attrs(path).expect("attrs");
                cur.insert("$policy".to_string(), serde_json::Value::from(UNPARSEABLE_POLICY.to_string()));
                exec.ctx.store.put_attrs(path, &cur).expect("corrupt");
                let before = exec.ctx.store.get_attrs(path).expect("attrs");
                let r = super::persist_object_data_checked(&exec.ctx, &d, &bob(), exec.ctx.atomic_invocation, None);
                assert!(matches!(r, Err(InvokeError::Unavailable(_))), "[owned={owned}] {r:?}");
                assert_eq!(exec.ctx.store.get_attrs(path).expect("attrs"), before, "[owned={owned}] nothing committed");
            }
        }
        /// The atomic-invocation commit refuses a write set whose bound object's governing policy became
        /// unresolvable between the call and the commit: `Unavailable` (not a trap) on every shape, and
        /// nothing is committed.
        fn atomic_commit_on_an_unresolvable_policy_reports_unavailable() {
            let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
            let mut exec = WasmtimeExecutor::new(store).expect("executor");
            exec.set_atomic_invocation(true);
            for (idx, shape) in ["bad-owner", "bad-policy", "ownerless"].iter().enumerate() {
                let path = format!("m3/{idx}");
                if *shape == "ownerless" {
                    let mut attrs = BTreeMap::new();
                    attrs.insert("k".to_string(), serde_json::Value::from("v".to_string()));
                    exec.ctx.store.put_attrs(&path, &attrs).expect("seed");
                } else {
                    put_protected(&exec, &path, "alice", r#"{"read":["public"],"write":["public"]}"#, &[]);
                }
                let dv =
                    verb_with("carol", vec![acl_pdef("ip", PropScope::Instance, Subject::Public, Subject::Public)]);
                let mut d = super::load_object_snapshot(&exec.ctx, &path, &path, &dv, &bob());
                d.instance_attrs.insert("ip".into(), "i".into());
                d.wrote_instance.insert("ip".into());
                let mut cur = exec.ctx.store.get_attrs(&path).expect("attrs");
                match *shape {
                    "bad-owner" => {
                        cur.insert("$owner".to_string(), serde_json::json!(7));
                    }
                    _ => {
                        cur.insert("$policy".to_string(), serde_json::Value::from(UNPARSEABLE_POLICY.to_string()));
                    }
                }
                exec.ctx.store.put_attrs(&path, &cur).expect("corrupt");
                let before = exec.ctx.store.get_attrs(&path).expect("attrs");
                let r = super::persist_object_data_checked(&exec.ctx, &d, &bob(), exec.ctx.atomic_invocation, None);
                assert!(matches!(r, Err(InvokeError::Unavailable(_))), "[{shape}] {r:?}");
                assert_eq!(exec.ctx.store.get_attrs(&path).expect("attrs"), before, "[{shape}] nothing committed");
            }
        }
        crate::tests::test_support::run_cases!(
            non_atomic_commit_on_an_unresolvable_policy_reports_unavailable,
            atomic_commit_on_an_unresolvable_policy_reports_unavailable,
        );
    }
}
