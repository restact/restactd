//! The verb-property management plane and resolution accessors.
//!
//! Backs `GET/PUT/DELETE :verb/{code,policy,meta,props}`: reading and replacing a
//! verb's code/source/policy/properties (each re-persisting and re-indexing),
//! plus the cheap resolvers the HTTP layer needs (kind, produces, descriptors,
//! registered script languages) and the per-tenant quota shims.

use super::*;

impl WasmtimeExecutor {
    // ---- Verb-property management plane (Milestone F-1) --------------------

    /// The resolved verb's authorization policy (for an access check).
    pub fn verb_policy(&self, route: &str) -> Option<Policy> {
        let (op, v) = split_route(route);
        self.ctx.registry.resolve(op, v).map(|dv| dv.policy.clone())
    }

    /// The verb registered EXACTLY at `route` — no ancestor walk (ADR-0060 D1).
    pub fn verb_registration_at(&self, route: &str) -> Option<crate::executors::ExactRegistration> {
        let (op, v) = split_route(route);
        self.ctx.registry.resolve_exact(op, v).map(|dv| crate::executors::ExactRegistration {
            policy: dv.policy.clone(),
            runs_as_owner: dv.runs_as_owner,
            invoker_grant: dv.invoker_grant,
            is_native: dv.native.is_some(),
        })
    }

    /// The resolved verb's component bytes + content hash (the `code` property).
    pub fn verb_code(&self, route: &str) -> Option<(Vec<u8>, String)> {
        let (op, v) = split_route(route);
        let dv = self.ctx.registry.resolve(op, v)?;
        let bytes = self.store.get_blob(&dv.sha256).ok().flatten()?;
        Some((bytes, dv.sha256.clone()))
    }

    /// The resolved verb's SOURCE representation (bytes, source hash, media type)
    /// for a source-language verb (ADR-0024); `None` for a wasm verb.
    pub fn verb_source(&self, route: &str) -> Option<(Vec<u8>, String, String)> {
        let (op, v) = split_route(route);
        let dv = self.ctx.registry.resolve(op, v)?;
        let src_sha = dv.source_sha256.clone()?;
        let bytes = self.store.get_blob(&src_sha).ok().flatten()?;
        Some((bytes, src_sha, dv.source_media_type.clone()))
    }

    /// The resolved verb's descriptor (the `meta` property).
    pub fn verb_info(&self, route: &str) -> Option<VerbInfo> {
        let (op, v) = split_route(route);
        self.ctx.registry.info(op, v)
    }

    /// Replace an existing verb's code, preserving its kind/limits/call-graph/
    /// policy/grant. Returns None if the verb does not exist.
    pub fn replace_code(
        &self,
        route: &str,
        wasm: &[u8],
    ) -> Option<std::result::Result<DeployInfo, DeployError>> {
        let (op, v) = split_route(route);
        let dv = self.ctx.registry.resolve(op, v)?;
        Some(self.deploy(
            route,
            wasm,
            DeployOptions {
                kind: dv.kind,
                limits: dv.limits,
                allowed_calls: dv.allowed_calls.clone(),
                source_media_type: dv.source_media_type.clone(),
                policy: dv.policy.clone(),
                grant_compose: dv.granted_compose,
                grant_data: dv.granted_data,
                grant_event: dv.granted_event,
                produces: dv.produces.clone(),
                runs_as_owner: dv.runs_as_owner,
                invoker_grant: dv.invoker_grant,
            },
        ))
    }

    /// Replace a source-language verb's source (ADR-0024), preserving its
    /// kind/limits/policy/grants and binding to the runtime for `media_type`.
    /// None if the verb does not exist.
    pub fn replace_source(
        &self,
        route: &str,
        source: &[u8],
        media_type: &str,
    ) -> Option<std::result::Result<DeployInfo, DeployError>> {
        let (op, v) = split_route(route);
        let dv = self.ctx.registry.resolve(op, v)?;
        Some(self.deploy_source(
            route,
            source,
            DeployOptions {
                kind: dv.kind,
                limits: dv.limits,
                allowed_calls: dv.allowed_calls.clone(),
                source_media_type: media_type.to_string(),
                policy: dv.policy.clone(),
                grant_compose: dv.granted_compose,
                grant_data: dv.granted_data,
                grant_event: dv.granted_event,
                produces: dv.produces.clone(),
                runs_as_owner: dv.runs_as_owner,
                invoker_grant: dv.invoker_grant,
            },
        ))
    }

    /// Replace a verb's policy, preserving its code/kind/limits/grant. Returns
    /// None if the verb does not exist.
    pub fn set_policy(
        &self,
        route: &str,
        policy: Policy,
    ) -> Option<std::result::Result<(), DeployError>> {
        let (op, v) = split_route(route);
        let dv = self.ctx.registry.resolve(op, v)?;
        // A source-backed verb's `sha256` is the SHARED runner — re-`deploy`ing
        // that blob as code would orphan the source and break invocation (the
        // runner expects a framed payload). Re-persist via deploy_source instead,
        // preserving the source binding while swapping the policy.
        if let Some(src_sha) = &dv.source_sha256 {
            let source = match self.store.get_blob(src_sha) {
                Ok(Some(b)) => b,
                _ => return Some(Err(DeployError::Io("source blob missing".into()))),
            };
            return Some(
                self.deploy_source(
                    route,
                    &source,
                    DeployOptions {
                        kind: dv.kind,
                        limits: dv.limits,
                        allowed_calls: dv.allowed_calls.clone(),
                        source_media_type: dv.source_media_type.clone(),
                        policy,
                        grant_compose: dv.granted_compose,
                        grant_data: dv.granted_data,
                        grant_event: dv.granted_event,
                        produces: dv.produces.clone(),
                        runs_as_owner: dv.runs_as_owner,
                        invoker_grant: dv.invoker_grant,
                    },
                )
                .map(|_| ()),
            );
        }
        let bytes = match self.store.get_blob(&dv.sha256) {
            Ok(Some(b)) => b,
            _ => return Some(Err(DeployError::Io("code blob missing".into()))),
        };
        Some(
            self.deploy(
                route,
                &bytes,
                DeployOptions {
                    kind: dv.kind,
                    limits: dv.limits,
                    allowed_calls: dv.allowed_calls.clone(),
                    source_media_type: dv.source_media_type.clone(),
                    policy,
                    grant_compose: dv.granted_compose,
                    grant_data: dv.granted_data,
                    grant_event: dv.granted_event,
                    produces: dv.produces.clone(),
                    runs_as_owner: dv.runs_as_owner,
                    invoker_grant: dv.invoker_grant,
                },
            )
            .map(|_| ()),
        )
    }

    /// Remove a verb (its `code` property → the verb on that object). Returns
    /// true if it existed.
    pub fn remove(&self, route: &str) -> bool {
        let (op, v) = split_route(route);
        let removed = self.ctx.registry.remove_exact(op, v);
        if removed {
            let _ = self.store.delete_deployment(route);
            // Tell peer nodes to drop this route too (ADR-0050); no-op single-node.
            self.ctx.coordinator.notify_registry_change(route);
        }
        removed
    }

    /// Read a verb's declared data properties (the `props` property).
    pub fn verb_props(&self, route: &str) -> Option<Vec<PropertyDefRecord>> {
        let (op, v) = split_route(route);
        self.ctx
            .registry
            .resolve(op, v)
            .map(|dv| dv.data_properties.iter().map(PropertyDefRecord::from_def).collect())
    }

    /// Replace a verb's declared data properties (the `props` property), keeping
    /// its code/policy/etc. Re-persists the record and re-indexes. None if the
    /// verb does not exist.
    pub fn set_properties(
        &self,
        route: &str,
        props: Vec<PropertyDefRecord>,
    ) -> Option<std::result::Result<(), DeployError>> {
        let recs = self.store.deployments().ok()?;
        let mut rec = recs.into_iter().find(|r| r.route == route)?;
        // Reject a property name already declared by a DIFFERENT verb on the same
        // object — otherwise resolution (and the ACL it drives) would depend on
        // registry order (review M-sec1).
        let (op, v) = split_route(route);
        let names: Vec<String> = props.iter().map(|p| p.name.clone()).collect();
        if let Some((name, other)) = self.ctx.registry.property_conflict(op, v, &names) {
            return Some(Err(DeployError::Conflict(format!(
                "property '{name}' is already declared by verb '{other}' on this object"
            ))));
        }
        rec.data_properties = props;
        if let Err(e) = self.store.put_deployment(&rec) {
            return Some(Err(DeployError::Io(e.to_string())));
        }
        let bytes = match self.store.get_blob(&rec.sha256) {
            Ok(Some(b)) => b,
            _ => return Some(Err(DeployError::Io("code blob missing".into()))),
        };
        let indexed = self.index_record(&rec, &bytes);
        if indexed.is_ok() {
            // Tell peer nodes to reload this route's (changed) properties (ADR-0050).
            self.ctx.coordinator.notify_registry_change(route);
        }
        Some(indexed)
    }

    /// Verb descriptors for the discovery document.
    pub fn descriptors(&self) -> Vec<VerbInfo> {
        self.ctx.registry.descriptors()
    }

    /// Registered source-language media types (ADR-0024), sorted. Empty if no
    /// interpreter runtime is built/registered.
    pub fn script_languages(&self) -> Vec<String> {
        let mut v: Vec<String> = self.ctx.script_runners.lock_safe().keys().cloned().collect();
        v.sort();
        v
    }

    /// Resolve a route to its verb kind (function/action), for OPTIONS.
    pub fn resolve_kind(&self, route: &str) -> Option<VerbKind> {
        let (object_path, verb) = split_route(route);
        self.ctx.registry.resolve(object_path, verb).map(|dv| dv.kind)
    }

    /// The route the verb is actually DEFINED on after ancestry resolution — it
    /// differs from `route` when the verb is inherited from an ancestor (MIN-10).
    /// Used to surface the defining object on a `GET :verb/code` of an inherited verb.
    pub fn resolve_defining_route(&self, route: &str) -> Option<String> {
        let (object_path, verb) = split_route(route);
        self.ctx.registry.resolve_def(object_path, verb).map(|(_, def_path)| {
            if def_path.is_empty() {
                format!(":{verb}")
            } else {
                format!("{def_path}:{verb}")
            }
        })
    }

    /// The resolved verb's declared output media type (`produces`; ADR-0023).
    /// A cheap resolve (no descriptor clone), for the per-invocation response
    /// content type — most verbs have none (review H-perf1).
    pub fn resolve_produces(&self, route: &str) -> Option<String> {
        let (object_path, verb) = split_route(route);
        self.ctx.registry.resolve(object_path, verb).and_then(|dv| dv.produces.clone())
    }

    /// Per-tenant quota check (for a backend that enforces quota out-of-band,
    /// e.g. the process-isolation backend that runs the verb in a worker).
    pub fn quota_exceeded(&self, principal: &str) -> Option<crate::quota::QuotaHit> {
        self.ctx.quotas.exceeded(principal)
    }

    /// Debit a tenant's quota by `fuel` compute units (and one invocation).
    pub fn quota_debit(&self, principal: &str, fuel: u64) {
        self.ctx.quotas.debit(principal, fuel);
    }

    /// Would storing `additional` blob bytes exceed `principal`'s storage quota?
    pub fn quota_storage_exceeded(&self, principal: &str, additional: u64) -> Option<crate::quota::QuotaHit> {
        self.ctx.quotas.is_storage_exceeded(principal, additional).then(crate::quota::QuotaHit::storage)
    }

    /// Record `bytes` of stored blob against `principal`'s storage quota (ADR-0053).
    pub fn quota_debit_storage(&self, principal: &str, bytes: u64) {
        self.ctx.quotas.debit_storage(principal, bytes);
    }
}
