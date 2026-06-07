//! The object data plane (the noun; ADR-0023).
//!
//! Reading and writing a bare object's instance-scoped attributes over REST
//! (`GET`/`PUT /v1/<obj>`), honoring per-property scope/ACL/`final`, object
//! ownership (`$owner`), and the per-object size caps. The shared scope/ACL
//! decision logic lives in `super::props`; the I/O lifecycle is owned here.

use super::*;

impl WasmtimeExecutor {
    // ---- Object data plane (the noun; ADR-0023) ----------------------------

    /// Read the instance-scoped data of a bare object as a name→value map,
    /// filtered to the properties `principal` may read (per-property ACL; an
    /// undeclared property defaults to public-read). `None` if the object has no
    /// stored data, or its path is not client-addressable. `shared`-scoped
    /// declared properties live under a separate `@shared/<def>` key and are NOT
    /// part of a concrete object's representation, so they are excluded here.
    pub fn object_get(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> Option<BTreeMap<String, String>> {
        // Reserved internal keys (e.g. `@shared/<def>`) are not addressable
        // objects; reading one directly would bypass the declaring property's
        // ACL (ADR-0023 / review C1+C2).
        if !is_addressable_object_path(object_path) {
            return None;
        }
        let attrs = self.ctx.store.get_attrs(object_path).unwrap_or_default();
        // Object-level read gate (ADR-0031): the baseline `$policy.read` gates the
        // WHOLE object, layered above the per-property ACLs below. The default
        // policy is public-read, so this is transparent until an owner sets a
        // restrictive `$policy`. A denial reads as `None` → 404 (and the object is
        // omitted from `GET /v1` listing, which is built on `object_get`), matching
        // the absent-indistinguishable convention — no existence oracle. Evaluated
        // even when the object has no local data, so an inherited-only representation
        // is gated too (an empty attrs map → default public-read → proceeds).
        let owner = attrs.get("$owner").map(String::as_str).unwrap_or("anonymous");
        if !crate::store::object_policy_from_attrs(&attrs).allows_read(principal, owner) {
            return None;
        }
        // Per-property read filter. We resolve each name's declaration individually
        // (rather than via the verb path's single-owner `prop_read`) because a
        // concrete object's stored keys may be declared by DIFFERENT verbs, each
        // with its own owner for the `owner` matcher; the atomic read decision
        // (`PropAcl::allows_read`, `PropScope`) is the same primitive both paths use.
        let mut readable: BTreeMap<String, String> = BTreeMap::new();
        for (name, value) in &attrs {
            // Reserved system fields (e.g. `$owner`, `$policy`) are never part of
            // the representation (concepts §13 / ADR-0023 / ADR-0031).
            if is_reserved_property(name) {
                continue;
            }
            let permitted = match self.ctx.registry.resolve_property(object_path, name) {
                // Read-permitted, and not a shared property (those aren't part of
                // this concrete object's representation).
                Some((p, owner, _def)) => {
                    p.scope != PropScope::Shared && p.acl.allows_read(principal, &owner)
                }
                None => true, // undeclared → instance-scoped, public read
            };
            if permitted {
                readable.insert(name.clone(), value.clone());
            }
        }
        // Value inheritance (ADR-0031): a declared property with `inherit` set that
        // this concrete object does NOT store locally takes the nearest ancestor's
        // stored value, then the declared `default`. Gated by the property's own
        // read ACL, so inheritance never reveals more than a direct read would. A
        // property with a LOCAL value (even one hidden by its read ACL) does not
        // inherit. Undeclared and non-`inherit` properties are untouched, so plain
        // REST is unaffected.
        for (p, decl_owner, _def) in self.ctx.registry.effective_properties(object_path) {
            if !p.inherit || p.scope == PropScope::Shared || attrs.contains_key(&p.name) {
                continue;
            }
            if !p.acl.allows_read(principal, &decl_owner) {
                continue;
            }
            if let Some(v) = inherited_value(self.ctx.store.as_ref(), object_path, &p.name, &p.default) {
                readable.insert(p.name.clone(), v);
            }
        }
        // 404 only when the object has neither local data nor any inherited value.
        // An object that exists (has stored attrs) but exposes no readable member
        // still returns an empty representation (as before); an object that exists
        // *only* by inheriting an ancestor's value returns that value (ADR-0031).
        if readable.is_empty() && attrs.is_empty() {
            return None;
        }
        Some(readable)
    }

    /// Every client-addressable object path that has stored data, sorted. The
    /// store returns raw keys (concrete paths AND internal `@shared/<def>` keys);
    /// the `@`-namespace keys are not addressable objects, so they are filtered out
    /// here (ADR-0028). Read-ACL filtering is applied per object by the caller.
    pub fn object_paths(&self) -> Vec<String> {
        let mut paths: Vec<String> = self
            .ctx
            .store
            .list_objects()
            .unwrap_or_default()
            .into_iter()
            .filter(|p| is_addressable_object_path(p))
            .collect();
        paths.sort();
        paths
    }

    /// Merge `incoming` into a bare object's instance-scoped data, honoring each
    /// property's write ACL, `final`, and scope, plus per-object size caps and
    /// the caller's quota. Held under the object's per-key lock so the
    /// read-modify-write is atomic.
    pub fn object_put(
        &self,
        object_path: &str,
        principal: &Principal,
        incoming: BTreeMap<String, String>,
    ) -> std::result::Result<(), InvokeError> {
        // Reserved internal keys are not writable through the data plane
        // (review C1: a `PUT /v1/@shared/<def>` would forge component-private
        // shared state, bypassing the declaring property's ACL/`final`).
        if !is_addressable_object_path(object_path) {
            return Err(InvokeError::Forbidden(
                "object path is empty or uses the reserved '@' namespace".into(),
            ));
        }
        // NOTE: per-tenant quota metering for client data-plane writes is applied
        // at the HTTP layer (`data_plane_op`), NOT here — host-initiated seeding
        // (`bootstrap_docs`) calls this method directly and must not consume a
        // tenant's quota (review H-sec3 + the bootstrap-quota regression).
        let lock = self.ctx.lock_for(object_path);
        let _held = lock.lock_safe();
        // A reload error must NOT default to empty — the write-back below would
        // then erase every other key on the object (review H1 / M-int1). Fail.
        let mut fresh = match self.ctx.store.get_attrs(object_path) {
            Ok(m) => m,
            Err(e) => return Err(InvokeError::Trap(format!("object reload failed: {e}"))),
        };
        // Object-level ownership (review M-sec2): the first writer owns the object
        // (`$owner`, a host-managed reserved field). An *undeclared* property is
        // governed by the object-level write policy (`$policy.write`, ADR-0031),
        // which defaults to owner-only — so undeclared object data is not
        // world-writable once owned (transparent under the anonymous-open default;
        // it bites under auth), and an owner MAY widen it (e.g. `write:[role:editor]`)
        // or set it via `$policy`. A *declared* property follows its own write ACL,
        // which is authoritative (ADR-0023) and independent of the object policy, so
        // role/scope delegation still works regardless of object ownership.
        let caller = principal.label();
        let object_owner = fresh.get("$owner").cloned();
        // Read from the reloaded `fresh`, so a `$policy` written earlier in THIS
        // request only takes effect on subsequent requests (no intra-request quirk).
        let object_policy = crate::store::object_policy_from_attrs(&fresh);
        for (name, _) in incoming.iter() {
            match self.ctx.registry.resolve_property(object_path, name) {
                Some((p, owner, _def)) => {
                    // `shared` state is single-valued on the definition object and
                    // not part of a concrete object's representation; it must be
                    // written through a verb's `object::set`, not the data plane
                    // (review H-sec1 — otherwise it misroutes to the instance key).
                    if p.scope == PropScope::Shared {
                        return Err(InvokeError::Forbidden(format!(
                            "property '{name}' is shared-scoped; write it through a verb"
                        )));
                    }
                    if !p.acl.allows_write(principal, &owner) {
                        return Err(InvokeError::Forbidden(format!(
                            "'{caller}' may not write property '{name}'"
                        )));
                    }
                    if p.final_ && fresh.contains_key(name) {
                        return Err(InvokeError::PropertyFinal(format!(
                            "property '{name}' is final (write-once) and already set"
                        )));
                    }
                }
                None => {
                    // `$policy` is the ONE reserved field a client may write — the
                    // object owner sets the object-level policy (ADR-0031). Every
                    // other `$`-name is a host-managed system field.
                    if is_reserved_property(name) && name != "$policy" {
                        return Err(InvokeError::Forbidden(format!(
                            "'{name}' is a reserved system field"
                        )));
                    }
                    // Undeclared properties (and `$policy` itself) are gated by the
                    // object-level write policy. The first write to an UNOWNED object
                    // is always allowed and stamps `$owner` below (first-writer-owns).
                    if let Some(o) = &object_owner {
                        if !object_policy.allows_write(principal, o) {
                            return Err(InvokeError::Forbidden(format!(
                                "'{caller}' may not write property '{name}'"
                            )));
                        }
                    }
                }
            }
        }
        for (name, value) in incoming {
            fresh.insert(name, value);
        }
        // Record the owner on first write (never overwritten; client `$` writes
        // are rejected above, so this is the only writer of `$owner`).
        fresh.entry("$owner".to_string()).or_insert_with(|| caller.to_string());
        // Per-object caps: bound key count and total serialized size so a single
        // object can't grow without limit (review H-sec3).
        if fresh.len() > MAX_OBJECT_KEYS {
            return Err(InvokeError::TooLarge(format!(
                "object would have {} properties; limit is {MAX_OBJECT_KEYS}",
                fresh.len()
            )));
        }
        let bytes: usize = fresh.iter().map(|(k, v)| k.len() + v.len()).sum();
        if bytes > MAX_OBJECT_BYTES {
            return Err(InvokeError::TooLarge(format!(
                "object data is {bytes} bytes; limit is {MAX_OBJECT_BYTES}"
            )));
        }
        self.ctx
            .store
            .put_attrs(object_path, &fresh)
            .map_err(|e| InvokeError::Trap(e.to_string()))
    }

    /// The object's owner (`$owner`), or `None` if unset / the object has no data.
    /// Host-side ACL helper for `DELETE /v1/<obj>`, mirroring the ownership rule
    /// `object_put` enforces on undeclared writes (the first writer owns it).
    pub fn object_owner(&self, object_path: &str) -> Option<String> {
        self.ctx.store.get_attrs(object_path).ok()?.get("$owner").cloned()
    }

    /// Read a bare object's effective object-level policy (`$policy`, ADR-0031) for
    /// the metadata channel `GET /v1/<obj>?meta=policy`. `$policy` is never part of
    /// the representation (filtered in `object_get`), so this is the read-back path.
    ///
    /// **Manage-authority gate:** only a principal the object's `write` policy admits
    /// may read the policy — that is exactly who may *set* `$policy` (the data plane
    /// gates `$policy` writes on the object's `write` policy), so "if you can change
    /// it, you can read it" (read-before-write). A denial — and a non-existent object
    /// — return `None` (the handler maps that to `404`), so the read is
    /// absent-indistinguishable: no existence or authorization oracle, matching the
    /// object read gate. The returned record is the **effective** policy (defaults
    /// filled for any dimension `$policy` left unset) rendered back to wire tokens.
    pub fn object_policy(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> Option<(String, crate::store::ObjectPolicyRecord)> {
        if !is_addressable_object_path(object_path) {
            return None;
        }
        let attrs = self.ctx.store.get_attrs(object_path).unwrap_or_default();
        // A non-existent object (no stored attrs) is indistinguishable from a denied
        // read: both `None` → 404.
        if attrs.is_empty() {
            return None;
        }
        let owner = attrs.get("$owner").map(String::as_str).unwrap_or("anonymous");
        let pol = crate::store::object_policy_from_attrs(&attrs);
        if !pol.allows_write(principal, owner) {
            return None;
        }
        // Render the effective policy back to wire tokens; `from_policy` drops any
        // `Subject::Never` so a corrupt stored token never surfaces as the literal
        // non-round-trippable `"never"` (see ObjectPolicyRecord::from_policy).
        Some((owner.to_string(), crate::store::ObjectPolicyRecord::from_policy(&pol)))
    }

    /// Delete a bare object's stored data (the noun; `DELETE /v1/<obj>`). In a
    /// COUPLED object-binding mode (`cascade = true`, ADR-0030) the object is the
    /// entity that owns its verbs, so also remove every verb bound EXACTLY to this
    /// concrete path (never an inherited `{id}`/ancestor verb — that would orphan
    /// sibling instances) and the shared state those verbs declared.
    ///
    /// **Fail-closed (SEC-2):** the cascade is NOT an authority escalation. Before
    /// removing anything it verifies `principal` may delete EVERY exactly-bound verb
    /// — the same `write` authority a direct `DELETE :verb/code` requires — and
    /// refuses the whole delete (`Forbidden`) if any verb is not the caller's to
    /// remove. So an object owner cannot cascade away a foreign-owned verb that the
    /// per-verb policy would otherwise protect. The check + the cascade + the data
    /// delete all run under the object's per-key lock, so the decision can't race a
    /// concurrent deploy/mutation (SEC-6 / TOCTOU).
    pub fn object_delete(
        &self,
        object_path: &str,
        principal: &Principal,
        cascade: bool,
    ) -> std::result::Result<(), InvokeError> {
        // Reserved internal keys are not client-addressable objects (a
        // `DELETE /v1/@shared/<def>` would forge component-private state, review C1).
        if !is_addressable_object_path(object_path) {
            return Err(InvokeError::Forbidden(
                "object path is empty or uses the reserved '@' namespace".into(),
            ));
        }
        let lock = self.ctx.lock_for(object_path);
        let _held = lock.lock_safe();
        // Existence + object-level delete gate (ADR-0031), under the lock so the
        // decision can't race a concurrent write/delete (TOCTOU). `$owner` is
        // present iff the object exists; the default `$policy.delete` is owner-only
        // (today's behavior), and an owner MAY open it (e.g. `delete:[role:admin]`).
        // A denial does not name the owner (SEC-4); not-found is distinct from
        // forbidden so the HTTP layer can map 404 vs 403.
        let attrs = self.ctx.store.get_attrs(object_path).unwrap_or_default();
        if attrs.is_empty() {
            return Err(InvokeError::NotFound);
        }
        let owner = attrs.get("$owner").map(String::as_str).unwrap_or("anonymous");
        if !crate::store::object_policy_from_attrs(&attrs).allows_delete(principal, owner) {
            return Err(InvokeError::Forbidden(format!(
                "'{}' may not delete object '{object_path}'",
                principal.label()
            )));
        }
        if cascade {
            let routes = self.ctx.registry.verbs_on_exact_path(object_path);
            // Fail-closed precheck: every bound verb must be the caller's to delete.
            for route in &routes {
                let (op, v) = split_route(route);
                if let Some(dv) = self.ctx.registry.resolve(op, v) {
                    if !dv.policy.allows(crate::policy::Action::Write, principal) {
                        return Err(InvokeError::Forbidden(format!(
                            "object '{object_path}' carries a verb ('{route}') you may not remove; \
                             delete or reassign it before deleting the object"
                        )));
                    }
                }
            }
            // Authorized: a verb bound to a concrete object has that object AS its
            // definition path, so the only shared-state key to prune is `@shared/<object>`.
            for route in &routes {
                let (op, v) = split_route(route);
                if self.ctx.registry.remove_exact(op, v) {
                    let _ = self.ctx.store.delete_deployment(route);
                }
            }
            let _ = self.ctx.store.delete_attrs(&format!("@shared/{object_path}"));
        }
        self.ctx
            .store
            .delete_attrs(object_path)
            .map_err(|e| InvokeError::Trap(e.to_string()))
    }
}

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

/// The nearest ANCESTOR object's stored value for `name` (walking the path
/// hierarchy, nearest first), or the declared `default` if no ancestor holds one
/// (ADR-0031 value inheritance). The object itself is excluded — the caller has
/// already determined it holds no local value. Shared with the verb snapshot path
/// (`invoke_core`) so REST and verb reads inherit identically.
pub(crate) fn inherited_value(
    store: &dyn VerbStore,
    object_path: &str,
    name: &str,
    default: &Option<String>,
) -> Option<String> {
    for ancestor in ancestor_paths(object_path) {
        if let Ok(attrs) = store.get_attrs(&ancestor) {
            if let Some(v) = attrs.get(name) {
                return Some(v.clone());
            }
        }
    }
    default.clone()
}

#[cfg(test)]
mod tests {
    use super::ancestor_paths;

    #[test]
    fn ancestor_paths_walks_strict_ancestors_nearest_first() {
        assert_eq!(ancestor_paths("docs/123"), vec!["docs".to_string()]);
        assert_eq!(ancestor_paths("a/b/c"), vec!["a/b".to_string(), "a".to_string()]);
        // A single-segment object inherits only from the (non-writable) root → none.
        assert!(ancestor_paths("docs").is_empty());
        assert!(ancestor_paths("").is_empty());
        // Leading/trailing/internal empty segments are ignored.
        assert_eq!(ancestor_paths("/x/y/"), vec!["x".to_string()]);
    }
}
