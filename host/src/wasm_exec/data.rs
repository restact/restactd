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
        if attrs.is_empty() {
            return None;
        }
        let readable: BTreeMap<String, String> = attrs
            .into_iter()
            // Reserved system fields (e.g. `$owner`) are never part of the
            // representation (concepts §13 / ADR-0023).
            .filter(|(name, _)| !is_reserved_property(name))
            .filter(|(name, _)| match self.ctx.registry.resolve_property(object_path, name) {
                // Read-permitted, and not a shared property (those aren't part of
                // this concrete object's representation).
                Some((p, owner, _def)) => {
                    p.scope != PropScope::Shared && p.acl.allows_read(principal, &owner)
                }
                None => true, // undeclared → instance-scoped, public read
            })
            .collect();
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
        // (`$owner`, a host-managed reserved field). An *undeclared* property may
        // be written only by the owner — so undeclared object data is no longer
        // world-writable once owned. (Under the anonymous-open default every
        // principal is `anonymous`, so this is transparent; it bites under auth.)
        // A *declared* property follows its own write ACL, which is authoritative.
        let caller = principal.label();
        let object_owner = fresh.get("$owner").cloned();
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
                    if is_reserved_property(name) {
                        return Err(InvokeError::Forbidden(format!(
                            "'{name}' is a reserved system field"
                        )));
                    }
                    if let Some(o) = &object_owner {
                        if o != caller {
                            return Err(InvokeError::Forbidden(format!(
                                "object is owned by '{o}'; '{caller}' may not write '{name}'"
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
