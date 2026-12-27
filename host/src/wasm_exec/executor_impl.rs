//! The `Executor` trait impl for [`WasmtimeExecutor`].
//!
//! Pure delegation: the protocol layer holds `Arc<dyn Executor>`, so a
//! process/microVM-isolated (ADR-0018) or cloud backend can replace the
//! in-process implementation without touching the HTTP layer. Each method
//! forwards to the inherent implementation in the sibling modules.

use super::*;
use crate::executors::Executor;

impl Executor for WasmtimeExecutor {
    fn identity_disclosed(&self) -> bool {
        self.ctx.identity.disclose_real
    }
    #[cfg(test)]
    fn deploy(&self, route: &str, wasm: &[u8], opts: DeployOptions) -> std::result::Result<DeployInfo, DeployError> {
        WasmtimeExecutor::deploy(self, route, wasm, opts)
    }
    #[cfg(test)]
    fn deploy_source(
        &self,
        route: &str,
        source: &[u8],
        opts: DeployOptions,
    ) -> std::result::Result<DeployInfo, DeployError> {
        WasmtimeExecutor::deploy_source(self, route, source, opts)
    }
    fn prepare_source_trusted(
        &self,
        route: &str,
        source: &[u8],
        opts: &DeployOptions,
    ) -> std::result::Result<PreparedDeploy, DeployError> {
        WasmtimeExecutor::prepare_source_trusted(self, route, source, opts)
    }
    fn withdraw_script_runtime(&self, media_type: &str) {
        WasmtimeExecutor::withdraw_script_runtime(self, media_type)
    }
    fn prepare_deploy(
        &self,
        route: &str,
        bytes: &[u8],
        want_wasm: bool,
        opts: &DeployOptions,
    ) -> std::result::Result<PreparedDeploy, DeployError> {
        WasmtimeExecutor::prepare_deploy(self, route, bytes, want_wasm, opts)
    }
    fn deploy_compiler(&self) -> Option<crate::compile_cache::DeployCompiler> {
        WasmtimeExecutor::deploy_compiler(self)
    }
    fn precheck_deploy(&self, route: &str, opts: &DeployOptions) -> std::result::Result<(), DeployError> {
        WasmtimeExecutor::precheck_deploy(self, route, opts)
    }
    fn prepare_deploy_compiled(
        &self,
        route: &str,
        bytes: &[u8],
        opts: &DeployOptions,
        component: crate::compile_cache::Loaded,
    ) -> std::result::Result<PreparedDeploy, DeployError> {
        WasmtimeExecutor::prepare_wasm_with(self, route, bytes, opts, Some(component))
    }
    #[cfg(test)]
    fn deploy_closure_gate(&self) {
        self.ctx.seams.pass(crate::compile_cache::GateStage::InClosure);
    }
    fn commit_deploy(
        &self,
        route: &str,
        bytes: &[u8],
        prepared: PreparedDeploy,
        opts: DeployOptions,
    ) -> std::result::Result<DeployInfo, DeployError> {
        WasmtimeExecutor::commit_deploy(self, route, bytes, prepared, opts)
    }
    fn register_script_runtime(
        &self,
        media_type: &str,
        wasm: &[u8],
    ) -> std::result::Result<String, RunnerRegisterError> {
        WasmtimeExecutor::register_script_runtime(self, media_type, wasm)
    }
    fn invoke(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
    ) -> std::result::Result<Vec<u8>, InvokeError> {
        WasmtimeExecutor::invoke(self, route, required, principal, input)
    }
    fn invoke_http(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
        entry: crate::http_verb::frame::HttpEntry,
    ) -> std::result::Result<crate::http_verb::frame::HttpOutcome, InvokeError> {
        WasmtimeExecutor::invoke_http(self, route, required, principal, input, entry)
    }
    fn restore_refusal(&self) -> Option<InvokeError> {
        WasmtimeExecutor::restore_refusal(self)
    }
    fn lookup_note(&self) -> u64 {
        WasmtimeExecutor::lookup_note(self)
    }
    fn miss_refusal(&self, note: u64) -> Option<InvokeError> {
        WasmtimeExecutor::miss_refusal(self, note)
    }
    fn descriptors(&self) -> Vec<VerbInfo> {
        WasmtimeExecutor::descriptors(self)
    }
    fn script_languages(&self) -> Vec<String> {
        WasmtimeExecutor::script_languages(self)
    }
    fn object_delete_supported(&self) -> bool {
        self.ctx.object_delete_supported
    }
    fn resolve_kind(&self, route: &str) -> Option<VerbKind> {
        WasmtimeExecutor::resolve_kind(self, route)
    }
    fn resolve_defining_route(&self, route: &str) -> Option<String> {
        WasmtimeExecutor::resolve_defining_route(self, route)
    }
    fn query_refusal(
        &self,
        route: &str,
        required: VerbKind,
        principal: &Principal,
        account: &crate::http_verb::webhook::account::CostAccount,
        q: &crate::query_params::ParsedQuery,
    ) -> Option<InvokeError> {
        WasmtimeExecutor::query_refusal(self, route, required, principal, account, q)
    }
    fn verb_policy(&self, route: &str) -> Option<Policy> {
        WasmtimeExecutor::verb_policy(self, route)
    }
    fn invoker_via(&self, route: &str) -> Vec<String> {
        WasmtimeExecutor::invoker_via(self, route)
    }
    fn verb_registration_at(&self, route: &str) -> Option<crate::executors::ExactRegistration> {
        WasmtimeExecutor::verb_registration_at(self, route)
    }
    fn absent_delete_removes(&self, route: &str, principal: &Principal) -> bool {
        self.ctx.absent_delete_removes(route, principal)
    }
    fn native_write_conflict(
        &self,
        route: &str,
        write: crate::registry::NativeWrite,
    ) -> Option<crate::registry::NativeConflict> {
        WasmtimeExecutor::native_write_conflict(self, route, write)
    }
    fn try_verb_code(&self, route: &str) -> std::io::Result<Option<(Vec<u8>, String)>> {
        WasmtimeExecutor::try_verb_code(self, route)
    }
    fn try_verb_source(&self, route: &str) -> std::io::Result<Option<(Vec<u8>, String, String)>> {
        WasmtimeExecutor::try_verb_source(self, route)
    }
    fn try_verb_history(&self, route: &str) -> std::io::Result<Option<crate::store::DeploymentRecord>> {
        WasmtimeExecutor::try_verb_history(self, route)
    }
    fn verb_info(&self, route: &str) -> Option<VerbInfo> {
        WasmtimeExecutor::verb_info(self, route)
    }
    fn set_advertised_features(&self, features: Arc<std::collections::BTreeSet<String>>) {
        WasmtimeExecutor::set_advertised_features(self, features)
    }
    fn advertised_features(&self) -> Option<Arc<std::collections::BTreeSet<String>>> {
        WasmtimeExecutor::advertised_features(self)
    }
    fn replace_code(
        &self,
        route: &str,
        wasm: &[u8],
        deployed_by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
        hint: Option<PreparedReplace>,
    ) -> Option<std::result::Result<DeployInfo, DeployError>> {
        WasmtimeExecutor::replace_code(self, route, wasm, deployed_by, via, hint)
    }
    fn replace_source(
        &self,
        route: &str,
        source: &[u8],
        media_type: &str,
        deployed_by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
        hint: Option<PreparedReplace>,
    ) -> Option<std::result::Result<DeployInfo, DeployError>> {
        WasmtimeExecutor::replace_source(self, route, source, media_type, deployed_by, via, hint)
    }
    fn code_target(&self, route: &str) -> std::io::Result<Option<CodeTarget>> {
        WasmtimeExecutor::code_target(self, route)
    }
    fn prepare_override(
        &self,
        from: &InheritedDefinition,
        copy: &OverrideWrite,
        bytes: &[u8],
    ) -> Option<PreparedReplace> {
        WasmtimeExecutor::prepare_override(self, from, copy, bytes)
    }
    fn commit_override(
        &self,
        from: &InheritedDefinition,
        copy: &OverrideWrite,
        bytes: &[u8],
        hint: Option<PreparedReplace>,
    ) -> std::result::Result<Overridden, DeployError> {
        WasmtimeExecutor::commit_override(self, from, copy, bytes, hint)
    }
    fn prepare_replace(&self, route: &str, bytes: &[u8], media_type: Option<&str>) -> Option<PreparedReplace> {
        WasmtimeExecutor::prepare_replace(self, route, bytes, media_type)
    }
    fn prepare_rollback(
        &self,
        route: &str,
        target_sha256: &str,
        target_source_sha256: Option<&str>,
        target_source_media_type: Option<&str>,
    ) -> Option<PreparedReplace> {
        WasmtimeExecutor::prepare_rollback(self, route, target_sha256, target_source_sha256, target_source_media_type)
    }
    fn set_policy(
        &self,
        route: &str,
        policy: Policy,
        deployed_by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
    ) -> Option<std::result::Result<(), DeployError>> {
        WasmtimeExecutor::set_policy(self, route, policy, deployed_by, via)
    }
    fn set_policy_hinted(
        &self,
        route: &str,
        policy: Policy,
        invoker_via: Option<Vec<String>>,
        deployed_by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
        hint: Option<PreparedReplace>,
    ) -> Option<std::result::Result<(), DeployError>> {
        WasmtimeExecutor::set_policy_hinted(self, route, policy, invoker_via, deployed_by, via, hint)
    }
    fn compile_scheduler(&self) -> Option<Arc<crate::compile_cache::sched::Scheduler>> {
        self.ctx.compile_sched.clone()
    }
    fn plan_policy_digest(&self, route: &str) -> Option<crate::compile_cache::StoredDigest> {
        WasmtimeExecutor::plan_policy_digest(self, route)
    }
    fn plan_rollback_digest(
        &self,
        route: &str,
        target_sha256: &str,
        target_source_sha256: Option<&str>,
        target_source_media_type: Option<&str>,
    ) -> Result<Option<crate::compile_cache::StoredDigest>, DeployError> {
        WasmtimeExecutor::plan_rollback_digest(
            self,
            route,
            target_sha256,
            target_source_sha256,
            target_source_media_type,
        )
    }
    fn read_stored_blob(&self, digest: &crate::compile_cache::StoredDigest) -> Option<Vec<u8>> {
        WasmtimeExecutor::read_stored_blob(self, digest)
    }
    fn verb_props(&self, route: &str) -> Option<Vec<PropertyDefRecord>> {
        WasmtimeExecutor::verb_props(self, route)
    }
    fn set_properties(
        &self,
        route: &str,
        props: Vec<PropertyDefRecord>,
        writer: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
    ) -> Option<std::result::Result<crate::executors::PropsWrite, DeployError>> {
        WasmtimeExecutor::set_properties(self, route, props, writer, via)
    }
    fn visit_property_overlaps(
        &self,
        rec: &crate::store::DeploymentRecord,
        visit: &mut dyn FnMut(crate::executors::DeclarationOverlap),
    ) -> std::io::Result<()> {
        WasmtimeExecutor::visit_property_overlaps(self, rec, visit)
    }
    fn reown(
        &self,
        route: &str,
        from: &str,
        to: &str,
    ) -> Option<std::result::Result<crate::executors::ReownVerbOutcome, DeployError>> {
        WasmtimeExecutor::reown(self, route, from, to)
    }
    fn rollback(
        &self,
        route: &str,
        target_sha256: &str,
        target_source_sha256: Option<&str>,
        target_source_media_type: Option<&str>,
        deployed_by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
        hint: Option<PreparedReplace>,
    ) -> Option<std::result::Result<DeployInfo, DeployError>> {
        WasmtimeExecutor::rollback(
            self,
            route,
            target_sha256,
            target_source_sha256,
            target_source_media_type,
            deployed_by,
            via,
            hint,
        )
    }
    fn remove(&self, route: &str) -> Option<std::result::Result<(), DeployError>> {
        WasmtimeExecutor::remove(self, route)
    }
    fn reload_route(&self, route: &str) {
        WasmtimeExecutor::reload_route(self, route)
    }
    fn refresh_held(&self, route: &str) -> std::io::Result<()> {
        WasmtimeExecutor::refresh_held(self, route)
    }
    fn refresh_held_repairing(&self, route: &str, may_repair: crate::executors::MayRepair<'_>) -> std::io::Result<()> {
        WasmtimeExecutor::refresh_held_repairing(self, route, may_repair)
    }
    fn refresh_definitions(&self, route: &str) -> std::io::Result<()> {
        WasmtimeExecutor::refresh_definitions(self, route)
    }
    fn reload_all(&self) {
        WasmtimeExecutor::reload_all(self)
    }
    fn reset(&self) -> std::result::Result<(), InvokeError> {
        WasmtimeExecutor::reset(self)
    }
    fn checkpoint(&self, dest: &std::path::Path) -> std::io::Result<()> {
        WasmtimeExecutor::checkpoint(self, dest)
    }
    #[cfg(test)]
    fn object_get(&self, object_path: &str, principal: &Principal) -> Option<crate::store::Attrs> {
        WasmtimeExecutor::object_get(self, object_path, principal)
    }
    fn object_get_checked(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<crate::store::Attrs>, InvokeError> {
        self.refuse_unknown_registry()?;
        self.ctx.read_object_checked(object_path, principal)
    }
    fn object_get_withheld(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<(crate::store::Attrs, Vec<Withheld>)>, InvokeError> {
        self.refuse_unknown_registry()?;
        self.ctx.read_object_withheld(object_path, principal)
    }
    fn object_get_repr(&self, object_path: &str, principal: &Principal) -> crate::executors::ObjectRepr {
        if self.ctx.registry.list_unread() {
            return crate::executors::ObjectRepr::Fault;
        }
        WasmtimeExecutor::object_get_repr(self, object_path, principal)
    }
    fn object_put(
        &self,
        object_path: &str,
        principal: &Principal,
        incoming: crate::store::Attrs,
        pre: Option<crate::Preconditions>,
    ) -> std::result::Result<bool, InvokeError> {
        self.refuse_unknown_registry()?;
        WasmtimeExecutor::object_put(self, object_path, principal, incoming, pre)
    }
    fn object_put_origin(
        &self,
        object_path: &str,
        principal: &Principal,
        incoming: crate::store::Attrs,
        removals: std::collections::BTreeSet<String>,
        pre: Option<crate::Preconditions>,
        origin: crate::ancestry_guard::CreateOrigin,
    ) -> std::result::Result<bool, InvokeError> {
        self.refuse_unknown_registry()?;
        WasmtimeExecutor::object_put_origin(self, object_path, principal, incoming, removals, pre, origin)
    }
    #[allow(clippy::too_many_arguments)]
    fn query_objects(
        &self,
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: usize,
        token: Option<&str>,
        principal: &Principal,
    ) -> Result<(Vec<crate::store::QueryObject>, Option<String>), crate::PageTokenError> {
        WasmtimeExecutor::query_objects(self, prefix, order_by, descending, predicate, limit, token, principal)
    }
    fn list_page(
        &self,
        prefix: &str,
        filter: Option<(&str, &str)>,
        mask: &std::collections::BTreeSet<String>,
        limit: usize,
        token: Option<&str>,
        principal: &Principal,
        deadline: Option<std::time::Instant>,
    ) -> Result<(Vec<crate::store::ListedObject>, Option<String>), crate::PageTokenError> {
        self.ctx.list_page(prefix, filter, mask, limit, token, principal, deadline)
    }
    fn object_put_blob_origin(
        &self,
        object_path: &str,
        principal: &Principal,
        content_type: &str,
        bytes: Vec<u8>,
        pre: Option<crate::Preconditions>,
        origin: crate::ancestry_guard::CreateOrigin,
    ) -> std::result::Result<bool, InvokeError> {
        self.refuse_unknown_registry()?;
        WasmtimeExecutor::object_put_blob_origin(self, object_path, principal, content_type, bytes, pre, origin)
    }
    fn object_get_blob_checked(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<(String, Vec<u8>)>, InvokeError> {
        self.refuse_unknown_registry()?;
        WasmtimeExecutor::object_get_blob_checked(self, object_path, principal)
    }
    fn object_directly_readable_checked(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<bool, InvokeError> {
        WasmtimeExecutor::object_directly_readable_checked(self, object_path, principal)
    }
    fn object_write_allowed_checked(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<bool, InvokeError> {
        WasmtimeExecutor::object_write_allowed_checked(self, object_path, principal)
    }
    fn object_governance_fault(&self, object_path: &str) -> bool {
        WasmtimeExecutor::object_governance_fault(self, object_path)
    }
    #[cfg(test)]
    fn replay_floor(&self, topic: &str) -> std::result::Result<u64, InvokeError> {
        self.ctx.replay_floor(topic)
    }
    fn judged_topic_read(
        &self,
        topic: &str,
        reader: Option<&Principal>,
        dated: bool,
        first: &mut dyn FnMut(),
    ) -> std::result::Result<crate::executors::TopicRead, InvokeError> {
        self.ctx.judged_topic_read(topic, reader, dated, first)
    }
    fn readers_can_read(&self, object_path: &str, principal: &Principal) -> crate::policy::Decision {
        WasmtimeExecutor::readers_can_read(self, object_path, principal)
    }
    fn quota_egress_exceeded(&self, tenant: &str) -> Option<crate::quota::QuotaHit> {
        WasmtimeExecutor::quota_egress_exceeded(self, tenant)
    }
    fn quota_debit_egress(&self, tenant: &str, bytes: u64, wall_ms: u64) {
        WasmtimeExecutor::quota_debit_egress(self, tenant, bytes, wall_ms)
    }
    fn object_get_for_use(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<(crate::store::Attrs, Vec<crate::wasm_exec::Withheld>)>, InvokeError> {
        self.refuse_unknown_registry()?;
        self.ctx.read_object_for_use(object_path, principal)
    }
    fn object_own_policy_raw(&self, object_path: &str) -> std::result::Result<Option<String>, InvokeError> {
        WasmtimeExecutor::object_own_policy_raw(self, object_path)
    }
    fn object_owner(&self, object_path: &str) -> std::result::Result<Option<String>, InvokeError> {
        WasmtimeExecutor::object_owner(self, object_path)
    }
    fn object_policy(
        &self,
        object_path: &str,
        principal: &Principal,
        raw: bool,
    ) -> std::result::Result<Option<crate::executors::PolicyReadback>, InvokeError> {
        WasmtimeExecutor::object_policy(self, object_path, principal, raw)
    }
    fn object_access(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<crate::executors::ObjectAccess>, InvokeError> {
        WasmtimeExecutor::object_access(self, object_path, principal)
    }
    fn object_provenance(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<serde_json::Value>, InvokeError> {
        WasmtimeExecutor::object_provenance(self, object_path, principal)
    }
    fn accessor_read_advisory(
        &self,
        route: &str,
        caller: &Principal,
        anonymous_only: bool,
    ) -> Option<crate::executors::AccessorAdvisory> {
        WasmtimeExecutor::accessor_read_advisory(self, route, caller, anonymous_only)
    }
    fn hook_reader_gap(&self, route: &str, owner: &str) -> bool {
        self.ctx.hook_reader_gap(route, owner)
    }
    fn object_delete(
        &self,
        object_path: &str,
        principal: &Principal,
        cascade: bool,
        pre: Option<&crate::Preconditions>,
    ) -> std::result::Result<(), InvokeError> {
        self.refuse_unknown_registry()?;
        WasmtimeExecutor::object_delete(self, object_path, principal, super::CascadeMode::of_coupled(cascade), pre)
    }
    fn verb_creation_gate(&self, route: &str, owner: &str) -> Result<(), crate::quota::VerbCapRefusal> {
        WasmtimeExecutor::verb_creation_gate(self, route, owner)
    }
    fn quota_exceeded(&self, tenant: &str) -> Option<crate::quota::QuotaHit> {
        WasmtimeExecutor::quota_exceeded(self, tenant)
    }
    fn quota_debit(&self, tenant: &str, fuel: u64) {
        WasmtimeExecutor::quota_debit(self, tenant, fuel)
    }
    fn secret_seal(
        &self,
        object_path: &str,
        principal: &Principal,
        value: zeroize::Zeroizing<Vec<u8>>,
        if_version: Option<&str>,
        origin: crate::ancestry_guard::CreateOrigin,
    ) -> std::result::Result<Sealed, InvokeError> {
        WasmtimeExecutor::secret_seal(self, object_path, principal, value, if_version, origin)
    }
    fn secret_mount_delete(
        &self,
        object_path: &str,
        principal: &Principal,
        pre: &crate::Preconditions,
        cascade: bool,
    ) -> std::result::Result<(), InvokeError> {
        WasmtimeExecutor::secret_mount_delete(self, object_path, principal, pre, cascade)
    }
}
