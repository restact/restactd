//! The `Executor` seam.
//!
//! REST/ACT keeps its protocol/HTTP layer independent of *where* a verb's
//! WebAssembly actually runs. The HTTP layer holds an `Arc<dyn Executor>`; the
//! reference in-process [`WasmtimeExecutor`](crate::wasm_exec::WasmtimeExecutor)
//! implements it today, and a process- or microVM-isolated backend (ADR-0018)
//! or a cloud adapter (Cloudflare Workers for Platforms, AWS Lambda, Cloud Run,
//! Azure Hyperlight-Wasm) can implement it later without touching the protocol
//! layer. See `spec/concepts.md` §10.

use crate::auth::Principal;
use crate::policy::Policy;
use crate::registry::VerbInfo;
use crate::store::PropertyDefRecord;
use crate::wasm_exec::{DeployError, DeployInfo, DeployOptions, InvokeError, VerbKind};

/// A pluggable execution backend for ACT verbs: the deploy pipeline, invocation
/// (with the method/kind, authorization, attenuation, limits, and quota the
/// implementation enforces), and the verb-property management plane.
pub trait Executor: Send + Sync {
    /// Deploy a verb from its component bytes under `route`: validate, enforce
    /// the import allow-list, persist (content-addressed), and index it.
    fn deploy(
        &self,
        route: &str,
        wasm: &[u8],
        opts: DeployOptions,
    ) -> Result<DeployInfo, DeployError>;

    /// Invoke a verb as a request root for `principal` (enforces method/kind,
    /// authorization, attenuation, limits, and the per-tenant quota).
    fn invoke(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
    ) -> Result<Vec<u8>, InvokeError>;

    /// Verb descriptors for the discovery document.
    fn descriptors(&self) -> Vec<VerbInfo>;

    /// The resolved verb's kind (function/action), for OPTIONS / method checks.
    fn resolve_kind(&self, route: &str) -> Option<VerbKind>;

    /// The resolved verb's declared output media type (`produces`; ADR-0023).
    fn resolve_produces(&self, route: &str) -> Option<String>;

    /// The resolved verb's authorization policy (`policy` property).
    fn verb_policy(&self, route: &str) -> Option<Policy>;

    /// The resolved verb's component bytes + content hash (`code` property).
    fn verb_code(&self, route: &str) -> Option<(Vec<u8>, String)>;

    /// The resolved verb's descriptor (`meta` property).
    fn verb_info(&self, route: &str) -> Option<VerbInfo>;

    /// Replace an existing verb's code, preserving its other metadata.
    fn replace_code(&self, route: &str, wasm: &[u8]) -> Option<Result<DeployInfo, DeployError>>;

    /// Replace an existing verb's policy.
    fn set_policy(&self, route: &str, policy: Policy) -> Option<Result<(), DeployError>>;

    /// The resolved verb's declared data properties (`props` property; ADR-0020).
    fn verb_props(&self, route: &str) -> Option<Vec<PropertyDefRecord>>;

    /// Replace an existing verb's declared data properties (`props` property).
    fn set_properties(
        &self,
        route: &str,
        props: Vec<PropertyDefRecord>,
    ) -> Option<Result<(), DeployError>>;

    /// Remove a verb. Returns true if it existed.
    fn remove(&self, route: &str) -> bool;

    /// Read a bare object's instance data (the noun), filtered to what
    /// `principal` may read. `None` → the object has no stored data (ADR-0023).
    fn object_get(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> Option<std::collections::BTreeMap<String, String>>;

    /// Merge a JSON object's fields into a bare object's instance data, honoring
    /// per-property write ACL and `final` (ADR-0023).
    fn object_put(
        &self,
        object_path: &str,
        principal: &Principal,
        incoming: std::collections::BTreeMap<String, String>,
    ) -> Result<(), InvokeError>;

    /// Whether `tenant` is over its per-tenant quota (for metering data-plane
    /// writes at the HTTP layer; invocation metering is internal to `invoke`).
    fn quota_exceeded(&self, tenant: &str) -> bool;

    /// Record one metered operation (e.g. a data-plane write) against `tenant`.
    fn quota_debit(&self, tenant: &str, fuel: u64);
}
