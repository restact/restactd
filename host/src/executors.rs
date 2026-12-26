//! The `Executor` seam.
//!
//! REST:ACT keeps its protocol/HTTP layer independent of *where* a verb's
//! WebAssembly actually runs. The HTTP layer holds an `Arc<dyn Executor>`; the
//! reference in-process [`WasmtimeExecutor`](crate::wasm_exec::WasmtimeExecutor)
//! implements it today, and a process- or microVM-isolated backend (ADR-0018)
//! or a cloud adapter (Cloudflare Workers for Platforms, AWS Lambda, Cloud Run,
//! Azure Hyperlight-Wasm) can implement it later without touching the protocol
//! layer. See [`concepts.md`](https://github.com/restact/restact/blob/main/concepts.md) §10.

use crate::auth::Principal;
use crate::policy::{Decision, Policy};
use crate::quota::QuotaHit;
use crate::registry::{NativeConflict, NativeWrite, VerbInfo};
use crate::store::{ObjectPolicyRecord, PropertyDefRecord};
/// What a reown changed on one verb (ADR-0111 D3's response entry).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReownVerbOutcome {
    pub runs_as_cleared: bool,
    pub invoker_cleared: bool,
    pub paused: bool,
}

impl ReownVerbOutcome {
    /// The outcome a reown of `rec` has (also what a `dryRun` reports).
    pub fn for_record(rec: &crate::store::DeploymentRecord) -> Self {
        let (_, verb) = crate::wasm_exec::split_route(&rec.route);
        ReownVerbOutcome {
            runs_as_cleared: rec.runs_as_owner,
            invoker_cleared: rec.invoker_grant,
            paused: crate::wasm_exec::is_lifecycle_hook(verb),
        }
    }
}

use crate::wasm_exec::{
    CodeTarget, DeployError, DeployInfo, DeployOptions, InheritedDefinition, InvokeError, Overridden, OverrideWrite,
    PreparedDeploy, PreparedReplace, RunnerRegisterError, VerbKind,
};

/// Whether the request may repair this record, whose stored code is lost (ADR-0155 D4).
pub(crate) type MayRepair<'a> = &'a dyn Fn(&crate::store::DeploymentRecord) -> bool;

/// The [`MayRepair`] of a caller that repairs nothing.
pub(crate) fn no_repair(_: &crate::store::DeploymentRecord) -> bool {
    false
}

/// The fixed client message for a `$blob` reference that is dangling or corrupt (restact#999).
pub const DAMAGED_VALUE: &str = "the stored value is damaged";

/// A bare object's representation for one data-plane GET: its binary value, its
/// caller-readable JSON properties, or nothing (absent/read-denied). Returned by
/// [`Executor::object_get_repr`] so the handler reads the attribute map once.
pub enum ObjectRepr {
    /// A content-addressed binary value (`$blob`) — `(content_type, bytes)` and its ADR-0148 tag.
    Binary { content_type: String, bytes: Vec<u8>, etag: String },
    /// The caller-readable JSON properties (per-property ACL applied).
    /// The properties and the ADR-0148 tag of the same snapshot.
    Json(crate::store::Attrs, String),
    /// No data (object absent) or the read was denied (absent-indistinguishable).
    Absent,
    /// The read is refused with a registry problem, such as `memory-limit` past the bound on inherited values.
    Refused(crate::wasm_exec::InvokeError),
    /// The object store failed (own record unreadable, or the governing-policy
    /// walk could not complete, restact#205): the handler answers a 5xx, never a
    /// `404` that would misreport a fault as absence.
    Fault,
    /// A `$blob` reference whose bytes the store does not have, or whose bytes fail content-address
    /// verification (restact#999): damaged data, not an absent object. The handler answers a `500`
    /// with a fixed message; the sha and the store error are logged, never sent.
    Integrity,
}

/// A verb registration found at an EXACT `(object-path-pattern, verb)` key — no
/// ancestor walk (ADR-0060 D1). Backs the redeploy write-ACL gate: replacing a
/// verb at an already-registered exact key must satisfy THAT registration's own
/// policy, not some ancestor's (mirrors `PUT :verb/code`, which resolves the same
/// way property access already does).
pub struct ExactRegistration {
    /// The registration's authorization policy — `write` gates the replacement
    /// (D1); a non-owner replacement preserves this verbatim (D2).
    pub policy: Policy,
    /// The hash `:code`'s ETag names: the source's for a source-language verb, else the component's.
    pub code_sha: String,
    /// Whether the registration executes with its OWNER's authority (ADR-0044).
    /// A non-owner may never replace a runs-as-owner registration's code, and
    /// may never set `runs_as=owner` on a replacement (D2).
    pub runs_as_owner: bool,
    /// Whether the registration carries the invoker grant (ADR-0084), mirroring
    /// `runs_as_owner`'s D2 treatment: a non-owner may never replace an
    /// invoker-granted registration's code, and may never set `?invoker=1` on a
    /// replacement — granting frame-originator visibility is the reading verb's
    /// OWNER's decision, not a write-grantee's.
    pub invoker_grant: bool,
    /// The HTTP declaration, which holds the verify gate a deployment keeps or clears (ADR-0161 D4).
    pub http: Option<crate::http_verb::HttpDecl>,
    /// The grants the record holds, which a replacement that omits a flag keeps (ADR-0205).
    pub declared: crate::registry::DeclaredGrants,
}

/// A pluggable execution backend for ACT verbs: the deploy pipeline, invocation
/// (with the method/kind, authorization, attenuation, limits, and quota the
/// implementation enforces), and the verb-property management plane.
///
/// Crate-private: it is not part of the embedding surface.
///
/// ```compile_fail,E0603
/// use restactd::Executor;
/// ```
pub(crate) trait Executor: Send + Sync {
    /// Deploy a verb from its component bytes under `route`: validate, enforce
    /// the import allow-list, persist (content-addressed), and index it. The server deploys through
    /// `prepare_deploy` and `commit_deploy`; this one-call form is for tests.
    #[cfg(test)]
    fn deploy(&self, route: &str, wasm: &[u8], opts: DeployOptions) -> Result<DeployInfo, DeployError>;

    /// Deploy a verb from SOURCE authored in a language interpreted by a shared
    /// runtime (ADR-0024): store the source and bind it to the runtime — no
    /// per-upload compilation. `opts.source_media_type` selects the runtime;
    /// `UnsupportedLanguage` if none is registered. Tests only, like [`Self::deploy`].
    #[cfg(test)]
    fn deploy_source(&self, route: &str, source: &[u8], opts: DeployOptions) -> Result<DeployInfo, DeployError>;

    /// The slow, lock-free half of a deploy: compile and validate `bytes` (a wasm
    /// component when `want_wasm`, else source), touching neither the store nor the
    /// registry. [`Self::commit_deploy`] finishes it.
    fn prepare_deploy(
        &self,
        route: &str,
        bytes: &[u8],
        want_wasm: bool,
        opts: &DeployOptions,
    ) -> Result<PreparedDeploy, DeployError>;

    /// [`Self::prepare_deploy`] for source a seed directory ships (ADR-0193): the source check runs under the fixed
    /// `SEED_SOURCE_VALIDATE_WALL_MS` backstop, not the operator's upload window, which bounds untrusted uploads
    /// (ADR-0123). Default: the ordinary source preparation.
    fn prepare_source_trusted(
        &self,
        route: &str,
        source: &[u8],
        opts: &DeployOptions,
    ) -> Result<PreparedDeploy, DeployError> {
        self.prepare_deploy(route, source, false, opts)
    }

    /// How a deploy gets its component without a wasm permit or a lock (ADR-0164 D4): `Some` when this
    /// executor compiles uploads in a compile child. The default compiles in the closure that prepares.
    fn deploy_compiler(&self) -> Option<crate::compile_cache::DeployCompiler> {
        None
    }

    /// The cheap, bytes-independent refusals of [`Self::prepare_deploy`] for a component upload, run before
    /// any compile is paid for. Default: none.
    fn precheck_deploy(&self, _route: &str, _opts: &DeployOptions) -> Result<(), DeployError> {
        Ok(())
    }

    /// [`Self::prepare_deploy`] for a component upload whose compile already ran ([`Self::deploy_compiler`]).
    fn prepare_deploy_compiled(
        &self,
        route: &str,
        bytes: &[u8],
        opts: &DeployOptions,
        _component: crate::compile_cache::Loaded,
    ) -> Result<PreparedDeploy, DeployError> {
        self.prepare_deploy(route, bytes, true, opts)
    }

    /// Whether verbs are given real caller identities (ADR-0173 D1); drives discovery's `identity-real`.
    fn identity_disclosed(&self) -> bool;

    /// Test seam: park inside the deploy's blocking closure.
    #[cfg(test)]
    fn deploy_closure_gate(&self) {}

    /// The short half of a deploy: persist and index what [`Self::prepare_deploy`]
    /// validated. `deploy`/`deploy_source` are the two halves back to back.
    fn commit_deploy(
        &self,
        route: &str,
        bytes: &[u8],
        prepared: PreparedDeploy,
        opts: DeployOptions,
    ) -> Result<DeployInfo, DeployError>;

    /// Register the shared interpreter runtime for a source media type
    /// (ADR-0024). Returns the runner component's content hash.
    fn register_script_runtime(&self, media_type: &str, wasm: &[u8]) -> Result<String, RunnerRegisterError>;

    /// Withdraw a source media type's interpreter tier from new deploys and discovery
    /// (a runner pin the file did not match). Verbs already deployed keep their runner.
    fn withdraw_script_runtime(&self, media_type: &str);

    /// Invoke a verb as a request root for `principal` (enforces method/kind,
    /// authorization, attenuation, limits, and the per-tenant quota).
    fn invoke(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
    ) -> Result<Vec<u8>, InvokeError>;

    /// [`Self::invoke`] for an HTTP request root (ADR-0161 D8): the entry is the root frame's
    /// request and its cost account is the quota key. A verb that is not an HTTP verb answers
    /// `200` and its bytes. Never a second path: each backend runs its `invoke` path. In process the
    /// root sees the entry's method and the outcome carries the frame's content type. Under
    /// `RESTACT_ISOLATION=process` the parent hands the worker the method, the entry kind, the declared
    /// request header fields it extracted and a pin of the record it resolved; the worker answers the response its frame assembled, and the parent
    /// checks it again against its own record, so the outcome is what the parent accepted. A worker
    /// whose record differs from the pin runs nothing and the call is [`InvokeError::Superseded`].
    fn invoke_http(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
        entry: crate::http_verb::frame::HttpEntry,
    ) -> Result<crate::http_verb::frame::HttpOutcome, InvokeError>;

    /// The refusal every request gets while this executor cannot say what the store holds, so it serves nothing:
    /// from a reset's clear until its wipe ends (ADR-0047), on an isolation worker whose restore could not list the
    /// deployments, or on a node whose failed reset could not list what the wipe left (ADR-0016).
    fn restore_refusal(&self) -> Option<InvokeError> {
        None
    }

    /// Taken before a look-up that may find no verb; [`miss_refusal`](Self::miss_refusal) reads it. No default:
    /// a wrapper that kept one would count every miss.
    fn lookup_note(&self) -> u64;

    /// What a look-up that found nothing is answered with when it does not count: the registry was not ready at
    /// `note`, or changed since. `None` means no verb was there.
    fn miss_refusal(&self, note: u64) -> Option<InvokeError>;

    /// Does this executor offer `object.delete` and `object.delete-at` (feature `object-delete`)? The one
    /// switch discovery's token and the upload refusal both read.
    fn object_delete_supported(&self) -> bool {
        false
    }

    /// Verb descriptors for the discovery document.
    fn descriptors(&self) -> Vec<VerbInfo>;

    /// Registered source-language media types (ADR-0024), for discovery.
    fn script_languages(&self) -> Vec<String>;

    /// The resolved verb's kind (function/action), for OPTIONS / method checks.
    fn resolve_kind(&self, route: &str) -> Option<VerbKind>;

    /// The route the verb is actually DEFINED on after ancestry resolution (differs
    /// from `route` for an inherited verb; MIN-10). `None` if no verb resolves.
    fn resolve_defining_route(&self, route: &str) -> Option<String>;

    /// The refusal of the query `q` for a `required` call of the verb `route` resolves to (restactd#2206), or
    /// `None` when the call goes on to its ordinary answer: no definition, a caller the execute policy refuses, a
    /// differing kind, or `account` over its quota. A policy that could not be decided is a refusal here, the `503`
    /// (ADR-0108 D7). Required of every executor so a wrapper cannot skip it. Reads the policy, so call it off the
    /// reactor.
    fn query_refusal(
        &self,
        route: &str,
        required: VerbKind,
        principal: &Principal,
        account: &crate::http_verb::webhook::account::CostAccount,
        q: &crate::query_params::ParsedQuery,
    ) -> Option<InvokeError>;

    /// The resolved verb's authorization policy (`policy` property).
    fn verb_policy(&self, route: &str) -> Option<Policy>;

    /// The accounts the resolved verb's policy lists in `invokerVia` (ADR-0084 rule 7).
    fn invoker_via(&self, _route: &str) -> Vec<String> {
        Vec::new()
    }

    /// The verb registered EXACTLY at `route` (no ancestor walk) — `None` if the
    /// exact key has no registration (a fresh deploy target; ADR-0060 D1). Backs
    /// the `POST /act/modules` redeploy gate: a route this DOES resolve is a
    /// replacement of existing ACL-protected data, gated on its own `write`, not
    /// on a route this resolves to via ancestry (that stays first-deployer-owns).
    fn verb_registration_at(&self, route: &str) -> Option<ExactRegistration>;

    /// Whether the `DELETE` of the absent object the verb at `route` is bound to would remove that verb, its closed
    /// declarations aside. The default admits nothing.
    fn absent_delete_removes(&self, _route: &str, _principal: &Principal) -> bool {
        false
    }

    /// Whether a `write` at `route` collides with a native verb (ADR-0052 sub-decision 2). Reads the route
    /// and the registry only. Required, so an executor cannot skip the check by omission.
    fn native_write_conflict(&self, route: &str, write: NativeWrite) -> Option<NativeConflict>;

    /// The resolved verb's component bytes + content hash (`code` property). `Err` is a store fault a retry
    /// can clear; this and its two siblings have no default, so no executor reports a fault as absent.
    fn try_verb_code(&self, route: &str) -> std::io::Result<Option<(Vec<u8>, String)>>;

    /// The resolved verb's SOURCE representation — bytes, source hash, media
    /// type — for a source-language verb (ADR-0024); `None` for a wasm verb.
    /// Backs `GET …:verb/code` content negotiation on `Accept`.
    fn try_verb_source(&self, route: &str) -> std::io::Result<Option<(Vec<u8>, String, String)>>;

    #[cfg(test)]
    fn verb_code(&self, route: &str) -> Option<(Vec<u8>, String)> {
        self.try_verb_code(route).ok().flatten()
    }
    #[cfg(test)]
    fn verb_source(&self, route: &str) -> Option<(Vec<u8>, String, String)> {
        self.try_verb_source(route).ok().flatten()
    }

    /// The resolved verb's descriptor (`meta` property).
    fn verb_info(&self, route: &str) -> Option<VerbInfo>;
    /// Give the executor the feature tokens the server advertises, so it refuses a verb that
    /// requires one outside the set (draft, Deployment profile, "Required features").
    fn set_advertised_features(&self, features: std::sync::Arc<std::collections::BTreeSet<String>>);
    /// The set last given to `set_advertised_features`; none until then, and a verb that requires a
    /// token is refused and hidden against none, so invocation and discovery share one predicate.
    fn advertised_features(&self) -> Option<std::sync::Arc<std::collections::BTreeSet<String>>>;

    /// Replace an existing verb's code, preserving its other metadata. `None` without a registration
    /// at exactly `route`; an inherited path is `commit_override`'s.
    /// `deployed_by` (ADR-0089) is the identity performing this replace call.
    fn replace_code(
        &self,
        route: &str,
        wasm: &[u8],
        deployed_by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
        hint: Option<PreparedReplace>,
    ) -> Option<Result<DeployInfo, DeployError>>;

    /// Replace a source-language verb's source (ADR-0024), preserving its other
    /// metadata and binding to the runtime for `media_type`. `deployed_by` —
    /// see `replace_code`.
    fn replace_source(
        &self,
        route: &str,
        source: &[u8],
        media_type: &str,
        deployed_by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
        hint: Option<PreparedReplace>,
    ) -> Option<Result<DeployInfo, DeployError>>;

    /// What a `PUT :verb/code` at `route` writes; `Ok(None)` when the store and the registry disagree about
    /// the exact route (ADR-0215). This and the two below are required, so no executor skips them.
    fn code_target(&self, route: &str) -> std::io::Result<Option<CodeTarget>>;

    /// [`Self::prepare_replace`] for an override; the result goes to `commit_override` as its `hint`.
    fn prepare_override(
        &self,
        from: &InheritedDefinition,
        copy: &OverrideWrite,
        bytes: &[u8],
    ) -> Option<PreparedReplace>;

    /// Store the saver's own definition from `from`; refused if the route holds a record.
    fn commit_override(
        &self,
        from: &InheritedDefinition,
        copy: &OverrideWrite,
        bytes: &[u8],
        hint: Option<PreparedReplace>,
    ) -> Result<Overridden, DeployError>;

    /// Compile a replacement of `route`'s code ahead of the locks that serialize it, so the
    /// slow half runs outside them: `media_type` is `None` for a wasm component, else the
    /// source language. The result goes to `replace_code` / `replace_source` as their `hint`.
    /// `None` without a registration at exactly `route`.
    fn prepare_replace(&self, route: &str, bytes: &[u8], media_type: Option<&str>) -> Option<PreparedReplace>;

    /// [`Self::prepare_replace`] for a rollback to the named history entry; the result goes to
    /// `rollback` as its `hint`. `None` when the verb or the target cannot be resolved.
    fn prepare_rollback(
        &self,
        route: &str,
        target_sha256: &str,
        target_source_sha256: Option<&str>,
        target_source_media_type: Option<&str>,
    ) -> Option<PreparedReplace>;

    /// Replace an existing verb's policy. `deployed_by` — see `replace_code`
    /// (ADR-0089 D2 discards it here since the code itself is unchanged).
    fn set_policy(
        &self,
        route: &str,
        policy: Policy,
        deployed_by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
    ) -> Option<Result<(), DeployError>>;

    /// [`Self::set_policy`] with the component the write's plan compiled under the scheduler (ADR-0164 D4), and
    /// with the `invokerVia` list the write sets (`None` keeps it). The default stores no list, so it refuses one.
    fn set_policy_hinted(
        &self,
        route: &str,
        policy: Policy,
        invoker_via: Option<Vec<String>>,
        deployed_by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
        hint: Option<PreparedReplace>,
    ) -> Option<Result<(), DeployError>> {
        let _ = hint;
        if invoker_via.is_some() {
            return Some(Err(DeployError::Internal("this executor does not store invokerVia".into())));
        }
        self.set_policy(route, policy, deployed_by, via)
    }

    /// The compile scheduler, when compiles run in a child (ADR-0164). `None` compiles in this process.
    fn compile_scheduler(&self) -> Option<std::sync::Arc<crate::compile_cache::sched::Scheduler>> {
        None
    }

    /// The stored code a policy write would re-validate, by digest, for a write's plan.
    fn plan_policy_digest(&self, _route: &str) -> Option<crate::compile_cache::StoredDigest> {
        None
    }

    /// The Wasm history entry a rollback names, by the entry's own digest, for a write's plan.
    fn plan_rollback_digest(
        &self,
        _route: &str,
        _target_sha256: &str,
        _target_source_sha256: Option<&str>,
        _target_source_media_type: Option<&str>,
    ) -> Result<Option<crate::compile_cache::StoredDigest>, DeployError> {
        Ok(None)
    }

    /// The stored blob a plan named, read once its compile slot is held.
    fn read_stored_blob(&self, _digest: &crate::compile_cache::StoredDigest) -> Option<Vec<u8>> {
        None
    }

    /// The resolved verb's declared data properties (`props` property; ADR-0020).
    fn verb_props(&self, route: &str) -> Option<Vec<PropertyDefRecord>>;

    /// Replace an existing verb's declared data properties (`props` property).
    fn set_properties(
        &self,
        route: &str,
        props: Vec<PropertyDefRecord>,
        writer: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
    ) -> Option<Result<PropsWrite, DeployError>>;

    /// Visits other verbs' declarations that overlap those of `rec`, for its `:verb/history`, one at a
    /// time and in no order. `visit` runs with no registry or store lock held.
    fn visit_property_overlaps(
        &self,
        rec: &crate::store::DeploymentRecord,
        visit: &mut dyn FnMut(DeclarationOverlap),
    ) -> std::io::Result<()>;

    /// ADR-0111 D3: move ONE verb's ownership `from` -> `to` as a single deployment-record
    /// write, clearing `runs_as_owner` and the invoker grant and pausing a lifecycle hook. The
    /// CALLER holds the ADR-0108 D11 per-verb critical section (`management::verb_section`, cluster-wide on PostgreSQL, ADR-0155).
    /// `None` when the route has no stored deployment or its owner is no longer `from`.
    fn reown(&self, route: &str, from: &str, to: &str) -> Option<Result<ReownVerbOutcome, DeployError>>;

    /// The full deployment record at EXACT `route` — current triple, owner,
    /// attribution, and the bounded history ring (ADR-0089 D3). Never blob
    /// bytes.
    fn try_verb_history(&self, route: &str) -> std::io::Result<Option<crate::store::DeploymentRecord>>;
    #[cfg(test)]
    fn verb_history(&self, route: &str) -> Option<crate::store::DeploymentRecord> {
        self.try_verb_history(route).ok().flatten()
    }

    /// Roll `route` back to a prior deployment named by its full hash triple,
    /// which must currently appear in its history ring (ADR-0089 D4). See
    /// `WasmtimeExecutor::rollback`'s doc comment for the full contract.
    #[allow(clippy::too_many_arguments)]
    fn rollback(
        &self,
        route: &str,
        target_sha256: &str,
        target_source_sha256: Option<&str>,
        target_source_media_type: Option<&str>,
        deployed_by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
        hint: Option<PreparedReplace>,
    ) -> Option<Result<DeployInfo, DeployError>>;

    /// Remove a verb. `None` if it didn't exist; `Some(Err(_))` if the
    /// durable store refused the write (I-1) — same house
    /// shape as `set_policy`/`set_properties`/`rollback` above.
    fn remove(&self, route: &str) -> Option<Result<(), DeployError>>;

    /// Reload ONE route's in-memory registry entry from the durable store, for
    /// cross-node control-plane sync (ADR-0050): re-index it if a deployment record
    /// exists, drop it if a peer removed it. Called by the PostgreSQL deployment
    /// LISTEN loop when a peer node deploys/removes/re-policies a verb. A no-op-cost
    /// path on a single node (it is simply never signalled). Best-effort.
    // Only the PostgreSQL deployment listener calls this; unused in a default build.
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    fn reload_route(&self, route: &str);

    /// Like [`reload_route`](Self::reload_route) but returns the store error, for the multi-node verb
    /// critical section (restact#204, #1177): re-read the route the caller holds the cluster lock
    /// on, taking neither the reconcile mutex nor a floor. A failed re-read must refuse the write, not decide on
    /// stale local state. It also fails when a record IS stored but this node cannot build its
    /// registry entry from it, unless it already fenced that code. No default: a silent no-op would fail open.
    fn refresh_held(&self, route: &str) -> std::io::Result<()>;

    /// [`refresh_held`](Self::refresh_held) that also lets through, fenced, a record whose code is lost when
    /// `may_repair` admits the request. The default admits nobody.
    fn refresh_held_repairing(&self, route: &str, _may_repair: MayRepair<'_>) -> std::io::Result<()> {
        self.refresh_held(route)
    }

    /// Re-read every stored definition that could resolve for the instance path (and drop local
    /// ones the store lacks), for a caller holding no cluster lock (restact#1167, #1177). No default: a silent no-op would fail open.
    fn refresh_definitions(&self, route: &str) -> std::io::Result<()>;

    /// Full registry reconcile from the durable store (ADR-0050): re-index every
    /// stored deployment and drop any in-memory entry the store no longer has. Run by
    /// the deployment listener on each (re)connect so a signal missed during a
    /// disconnect cannot leave a route permanently stale.
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    fn reload_all(&self);

    /// The operator clean-reset (ADR-0047): erase ALL tenant-accumulated state —
    /// deployments + blobs, object data, registrations, quota tallies, script
    /// runtimes and source caches — returning the backend to a fresh process
    /// over an empty store. The caller re-runs the (idempotent) startup
    /// bootstrap afterwards to restore the post-bootstrap baseline.
    fn reset(&self) -> Result<(), InvokeError>;

    /// Durable checkpoint (ADR-0048): copy the backend's durable state to
    /// `dest` as a best-effort point-in-time snapshot (crash-stop consistency —
    /// each store file is internally atomic, no global lock). Delegates to the
    /// backing `Store::checkpoint`; the snapshot of an `FsStore` is itself a
    /// valid store root.
    fn checkpoint(&self, dest: &std::path::Path) -> std::io::Result<()>;

    /// [`Self::object_get_checked`] with a store fault read as absent, so only tests use it.
    #[cfg(test)]
    fn object_get(&self, object_path: &str, principal: &Principal) -> Option<crate::store::Attrs>;

    /// Read a bare object's instance data (the noun), filtered to what `principal` may read
    /// (ADR-0023). `Ok(None)` is absent or unreadable; a store fault is an `Err`, never "absent".
    fn object_get_checked(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<crate::store::Attrs>, InvokeError>;

    /// [`Self::object_get_checked`] for a secret reference a call is about to use: a reader whom only `inherited`
    /// admits gets nothing (ADR-0062).
    fn object_get_for_use(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<crate::store::Attrs>, InvokeError> {
        let record = self.object_get_checked(object_path, principal)?;
        Ok(if record.is_some() && self.object_read_grants_use(object_path, principal)? { record } else { None })
    }

    /// [`Self::object_get_checked`] that also names the members with a value `principal` may not read, so a host-side
    /// reader never takes a withheld member as an absent one.
    fn object_get_withheld(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<(crate::store::Attrs, Vec<crate::wasm_exec::Withheld>)>, InvokeError>;

    /// Merge a JSON object's fields into a bare object's instance data, honoring
    /// per-property write ACL and `final` (ADR-0023). Returns whether the object was
    /// **newly created** by this write (no prior stored data), decided under the
    /// object lock — the data plane uses it to fire the right lifecycle hook (ADR-0035).
    /// `pre` is the optional data-plane `If-Match` / `If-None-Match` pair (ADR-0061,
    /// feature `atomic-conditional`; restact#182), evaluated against the
    /// object's tag (ADR-0148) INSIDE the write lock and AFTER the write authorization
    /// gate (RFC 9110 13.2.1: a caller who may not write gets `403`, never `412`), so
    /// two racing conditional writers resolve to exactly one success + one
    /// `PreconditionFailed` (412) and `If-None-Match: *` is a create-only write.
    /// `None` = unconditional.
    fn object_put(
        &self,
        object_path: &str,
        principal: &Principal,
        incoming: crate::store::Attrs,
        pre: Option<crate::Preconditions>,
    ) -> Result<bool, InvokeError>;

    /// [`Self::object_put`] for a request whose operator-exemption status the edge decided,
    /// and which may name properties to remove (`removals`, the `null` members of the body;
    /// feature `put-null-removes`).
    fn object_put_origin(
        &self,
        object_path: &str,
        principal: &Principal,
        incoming: crate::store::Attrs,
        removals: std::collections::BTreeSet<String>,
        pre: Option<crate::Preconditions>,
        origin: crate::ancestry_guard::CreateOrigin,
    ) -> Result<bool, InvokeError>;

    /// Ordered, prefix-scoped, ACL-filtered object query — the Collections query
    /// conventions (AIP-160 `order_by`/`filter`, AIP-158 keyset paging). Returns each
    /// readable object's FULL readable map (callers project `readMask`) in order, plus
    /// a continuation cursor when more remain. Backs `GET /act` and the native `query`
    /// capability (ADR-0052). ACL is enforced exactly as `object_get` — listing ⊆
    /// readable.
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
    ) -> Result<(Vec<crate::store::QueryObject>, Option<String>), crate::PageTokenError>;

    /// [`Self::query_objects`] for a listing in path order: each row's member count and only the values `mask`
    /// names. `filter` is an equality on a readable member. Past `deadline` the scan stops with
    /// `DeadlinePassed`; this default has no scan of its own to stop.
    #[allow(clippy::too_many_arguments)]
    fn list_page(
        &self,
        prefix: &str,
        filter: Option<(&str, &str)>,
        mask: &std::collections::BTreeSet<String>,
        limit: usize,
        token: Option<&str>,
        principal: &Principal,
        _deadline: Option<std::time::Instant>,
    ) -> Result<(Vec<crate::store::ListedObject>, Option<String>), crate::PageTokenError> {
        let (rows, next) = self.query_objects(prefix, None, false, filter, limit, token, principal)?;
        let listed = rows
            .into_iter()
            .map(|o| {
                let members = o.readable.len();
                let values = o.readable.into_iter().filter(|(name, _)| mask.contains(name)).collect();
                crate::store::ListedObject { path: o.path, members, values }
            })
            .collect();
        Ok((listed, next))
    }

    /// Store binary `bytes` (with `content_type`) as object `path`'s representation —
    /// the bytes go to the content-addressed blob store, the attrs hold a `$blob`
    /// reference (ADR-0053). Gated by the object-level write policy. Returns
    /// whether the object was newly created. `RESTACT_MAX_BLOB_BYTES`-capped.
    /// `pre` is the data-plane `If-Match` / `If-None-Match` pair, evaluated against
    /// the object's current tag (ADR-0148, as `GET` serves) under the
    /// write lock after the write authorization gate. `origin` is the request's
    /// creation-exemption status. The store charges the stored bytes to the row's `$owner`
    /// under the object lock, before the lifecycle reaction (ADR-0152); the caller makes
    /// only the call-quota pre-check (the data plane and `RouteExecutor` both do).
    fn object_put_blob_origin(
        &self,
        object_path: &str,
        principal: &Principal,
        content_type: &str,
        bytes: Vec<u8>,
        pre: Option<crate::Preconditions>,
        origin: crate::ancestry_guard::CreateOrigin,
    ) -> Result<bool, InvokeError>;

    /// Read object `path`'s binary representation `(content_type, bytes)`, ACL-gated against `principal`.
    /// `Ok(None)` if absent, not binary, or read-denied; a store fault (`Unavailable`, 503) or a dangling or
    /// corrupt `$blob` reference (`Internal`, 500) is `Err` (restact#999).
    fn object_get_blob_checked(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<(String, Vec<u8>)>, InvokeError>;

    /// ADR-0083 half 1 disclosure filter: could `principal` read `object_path`
    /// DIRECTLY right now (a `GET /act/<object_path>` would `200`, not `404`)? A
    /// policy check only — no verb code runs — so it is safe for `ProcessExecutor`
    /// to answer from its own in-process `inner` rather than a worker round-trip,
    /// exactly like `object_get_blob_checked`. A store fault is `Err` (`Unavailable`), so a caller
    /// can tell "cannot read" from "could not check" (restact#1082).
    fn object_directly_readable_checked(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<bool, InvokeError>;

    /// Whether the lifecycle hook at `route`, owned by `owner`, is skipped for another's object at its pattern
    /// that holds no `$policy`, for the deploy's warning. Stored state only, so `ProcessExecutor` answers it
    /// in-process.
    fn hook_reader_gap(&self, route: &str, owner: &str) -> bool;

    /// Could `principal` write the existing object `object_path` as the data plane would (its
    /// effective `$policy.write`, never a path-confined credential)? `Err` is a store fault or a
    /// governance walk that failed closed, never a denial. A pure stored-state check, answered
    /// in-process by `ProcessExecutor`. The coupled-binding deploy gate asks it of an object's owner.
    fn object_write_allowed_checked(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<bool, InvokeError>;

    /// The authorization floor of `topic`'s event replay (ADR-0158 D5): events at or below it were published
    /// before the latest change to the authority governing reads of the object, and are never replayed. `Err`
    /// is a store fault or a governance walk that failed closed, which the caller answers `503`. A pure
    /// stored-state read, so `ProcessExecutor` answers it in-process like `object_directly_readable_checked`.
    /// Tests only: a request reads it through [`Self::judged_topic_read`].
    #[cfg(test)]
    fn replay_floor(&self, topic: &str) -> std::result::Result<u64, InvokeError>;

    /// Runs `first`, the read check of `reader` and then the replay floor (ADR-0158 D7) as one judged pass.
    /// `Err` is a pass a reset's clear or wipe overlapped, and nothing it read or `first` took may be used. `reader` is `None`
    /// for a host topic; a frame with no seq is not `dated`.
    fn judged_topic_read(
        &self,
        topic: &str,
        reader: Option<&Principal>,
        dated: bool,
        first: &mut dyn FnMut(),
    ) -> std::result::Result<TopicRead, InvokeError>;

    /// restact#205: did a denial of `object_path` come from the object store failing
    /// (its own record unreadable, or the governing-policy walk could not complete)
    /// rather than from a policy decision? The handlers call this only on a denial,
    /// to answer `503` instead of the absent-indistinguishable `404`. Default `false`
    /// (an executor with no store of its own has no such fault).
    fn object_governance_fault(&self, _object_path: &str) -> bool {
        false
    }

    /// ADR-0108 D7: the `readers:<path>` resolver — may exactly `principal` read
    /// `object_path` right now? Live, `Unknown` on a store error (with a
    /// `warn`), and confined by the principal's path-scoped sub-token if it has
    /// one. Not the same as [`object_directly_readable_checked`](Self::object_directly_readable_checked):
    /// that one is a disclosure filter whose anchor walk skips store errors.
    fn readers_can_read(&self, object_path: &str, principal: &Principal) -> Decision;

    /// Read a bare object's representation for ONE data-plane GET — binary OR JSON OR
    /// absent — so the handler reads the attribute map a single time and branches,
    /// instead of a blob read then an object read, each re-reading it. Required, with no default: the two methods a default
    /// could compose return `Option` and cannot carry a store fault, so a default would answer an
    /// error as "absent" (restact#999). The ACL semantics are those of the two methods it replaces
    /// (object-level `$policy` for a blob, per-property ACL for JSON).
    fn object_get_repr(&self, object_path: &str, principal: &Principal) -> ObjectRepr;

    /// The object's owner (`$owner`), or `None` if unset / no data, or
    /// [`crate::store::UNMATCHABLE_OWNER`] when stored as a non-string (ADR-0136 D6). Host-side ACL
    /// helper for `DELETE /act/<obj>` (ADR-0030).
    ///
    /// `Err` is a store fault (`Unavailable`): never read it as "absent" (restact#1082).
    fn object_owner(&self, object_path: &str) -> std::result::Result<Option<String>, InvokeError>;

    /// Read a bare object's effective object-level policy (`$policy`, ADR-0031) as
    /// wire tokens, returning `(owner, {read,write,delete})`. This backs the
    /// metadata channel `GET /act/<obj>?meta=policy` — `$policy` stays out of the
    /// representation (concepts §13), so this is the only way to read it back.
    /// Gated on whoever may SET `$policy`: the nearest marked anchor's owner when one
    /// governs the object (alone, even when the object is itself a marked anchor), else the object's own owner (an ownerless object is owned by
    /// `anonymous`); no `write` grant admits it. Everyone else — and a non-existent object — get
    /// `None`, which the handler maps to `404` (absent-indistinguishable; no
    /// existence or authorization oracle, like the object read gate).
    /// `raw=true` returns the members the object's own `$policy` sets (an unset
    /// list is empty in the record — ADR-0034); `false` returns the EFFECTIVE policy (defaults
    /// filled — which under ADR-0062 may come from a governing anchor). The
    /// gate is identical for both. See [`PolicyReadback`] for the members.
    ///
    /// `Err` is a store fault on the object's own record or its governing-policy walk
    /// (`Unavailable`), never the `None` of an absent or denied object. Required, with no default.
    fn object_policy(
        &self,
        object_path: &str,
        principal: &Principal,
        raw: bool,
    ) -> std::result::Result<Option<PolicyReadback>, InvokeError>;

    /// The read-boundary advisory for a `get`/`list` accessor route: `Some` when its
    /// stored `execute` admits fewer callers than the object read it sits in front of, judged only from
    /// what `caller` may see (manage authority over every object consulted), else `None`. Pure reads;
    /// any fault or refused gate is `None`. `anonymous_only` is true on a host with no authentication.
    /// Required, with no default: a default `None` would silently drop the advisory under an executor
    /// that forgot to delegate.
    fn accessor_read_advisory(&self, route: &str, caller: &Principal, anonymous_only: bool)
        -> Option<AccessorAdvisory>;

    /// ADR-0109 D10: the provenance record of `object_path` for
    /// `GET /act/<obj>?meta=provenance` (`object-provenance`), or `None` when the
    /// object is absent or `principal` fails the object-level read gate -- the object's
    /// own `$policy.read`, or its governing anchor's (ADR-0062), exactly the first test a
    /// `GET` of it applies -- so a denial and an absent object are indistinguishable
    /// (`404`). A legacy object (written before the feature) answers `Some({})`.
    ///
    /// `Err` is a store fault (`Unavailable`), never the `None` of an absent or denied object.
    /// Required, with no default.
    fn object_provenance(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<serde_json::Value>, InvokeError>;

    /// The caller's own access for `GET /act/<obj>?meta=access` (ADR-0201): `None` is the `GET`'s refusal (a `404`,
    /// or a `503` via [`Self::object_governance_fault`]). `Err` is `Unavailable`. Required, with no default.
    fn object_access(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<Option<ObjectAccess>, InvokeError>;

    /// ADR-0094 D1 rule 1 / A3: the object's OWN stored `$policy`, verbatim, or
    /// `None` when it has none of its own; `Err` is a store fault. **Never** an inherited or default
    /// policy — the ancestor walk of ADR-0062 is deliberately not run, because
    /// the question this answers is "did someone write a governing policy ON
    /// this object", which is exactly what an inherited one does not answer.
    ///
    /// Host-internal and NOT principal-gated, unlike [`Self::object_policy`]
    /// (which is manage-gated and would therefore refuse the read-only grantee a
    /// mediated call must serve). Its one caller is `egress.rs`'s governance
    /// check, which never returns the record — only whether it is owner-only —
    /// so this discloses nothing to any caller. A policy check over
    /// already-committed state, not verb execution, so a process-isolation
    /// executor answers it in-process (the `object_directly_readable_checked`
    /// precedent).
    fn object_own_policy_raw(&self, object_path: &str) -> std::result::Result<Option<String>, InvokeError>;

    /// Whether `principal`, who reads the connector or secret reference at `object_path`, may use it: not when only
    /// `inherited` in its `read` list admits them (ADR-0094 D3). Host-internal, like
    /// [`Self::object_own_policy_raw`].
    fn object_read_grants_use(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<bool, InvokeError>;

    /// Delete a bare object's stored data (`DELETE /act/<obj>`; ADR-0028/0030). When
    /// `cascade` (a coupled object-binding mode), also remove the verbs bound
    /// exactly to this object and their shared state — but ONLY if `principal` may
    /// delete every such verb (fail-closed; else `Forbidden`), so the cascade is not
    /// an authority escalation past the per-verb `:code` DELETE.
    /// `pre` is the optional data-plane `If-Match` / `If-None-Match` pair, evaluated
    /// INSIDE the delete lock (ADR-0061), after the existence and delete-authority
    /// gates, so a conditional delete and a racing conditional write can't both win
    /// and a caller who may not delete gets `403`, never `412`.
    fn object_delete(
        &self,
        object_path: &str,
        principal: &Principal,
        cascade: bool,
        pre: Option<&crate::Preconditions>,
    ) -> Result<(), InvokeError>;

    /// `Some(hit)` when `tenant` is over its per-tenant quota (for metering
    /// data-plane writes at the HTTP layer; invocation metering is internal to
    /// `invoke`). The hit names the tripped dimension + window rollover so the
    /// 429 can carry an honest `Retry-After` and detail (ADR-0057).
    fn quota_exceeded(&self, tenant: &str) -> Option<QuotaHit>;

    /// RESTACT_QUOTA_VERBS: `Err` when a write at `route` would CREATE a stored deployment record for
    /// `owner` while `owner` already owns the cap many (or the count cannot be read). `Ok` with no
    /// cap, or when the route already has a stored record. Soft: read, not reserved. Required of
    /// every executor so a new wrapper cannot silently skip the cap.
    fn verb_creation_gate(&self, route: &str, owner: &str) -> Result<(), crate::quota::VerbCapRefusal>;

    /// Record one metered operation (e.g. a data-plane write) against `tenant`.
    fn quota_debit(&self, tenant: &str, fuel: u64);

    /// ADR-0094 D6: `Some(hit)` when `tenant` is at or over one of the three
    /// egress caps, counting the call about to run. Checked BEFORE a mediated
    /// call. Default `None` — a backend
    /// with no egress accounting never gates.
    fn quota_egress_exceeded(&self, _tenant: &str) -> Option<QuotaHit> {
        None
    }

    /// ADR-0094 D6: record one mediated call's measured bytes + wall time
    /// against `tenant`. Default no-op; the in-process executor tallies it.
    fn quota_debit_egress(&self, _tenant: &str, _bytes: u64, _wall_ms: u64) {}

    /// ADR-0087 D4: the secrets mount's `seal`, its create and rotate. `value` forwards to the configured backend and
    /// is zeroized; the persisted object write carries metadata only. `if_version` is compared with the reference's
    /// version under the object's write lock. The caller (`server::seal`) invokes this only for a path on the
    /// configured mount. Required, with no default, so no implementor drops `if_version` or `origin`.
    fn secret_seal(
        &self,
        object_path: &str,
        principal: &Principal,
        value: zeroize::Zeroizing<Vec<u8>>,
        if_version: Option<&str>,
        origin: crate::ancestry_guard::CreateOrigin,
    ) -> Result<crate::wasm_exec::Sealed, InvokeError>;

    /// ADR-0087 D4/R5: the mediated secrets mount's `DELETE` — purge the
    /// backend before removing the reference.
    /// `cascade` removes the verbs anchored at the object, as the ordinary `DELETE` does under
    /// a coupled binding mode.
    fn secret_mount_delete(
        &self,
        object_path: &str,
        principal: &Principal,
        pre: &crate::Preconditions,
        cascade: bool,
    ) -> Result<(), InvokeError>;
}

/// What one [`Executor::judged_topic_read`] pass found. The floor is `Ok(0)` where it was not read.
pub(crate) struct TopicRead {
    pub(crate) readable: std::result::Result<bool, InvokeError>,
    pub(crate) floor: std::result::Result<u64, InvokeError>,
}

/// ADR-0108 D7: the `readers:<path>` resolver over any [`Executor`]. Delegates
/// to [`Executor::readers_can_read`], which reads the live store on
/// every call (no cache) and refuses for an absent object, `Unknown` for a
/// store error, for exactly the principal passed.
pub(crate) struct ExecutorReaders<'a>(pub &'a dyn Executor);

impl crate::policy::ReadersResolver for ExecutorReaders<'_> {
    fn principal_can_read(&self, path: &str, principal: &Principal) -> Decision {
        self.0.readers_can_read(path, principal)
    }
}

/// How another verb's declaration of a property overlaps this verb's. Ordered as the wire names sort.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum OverlapKind {
    /// On a longer pattern under this verb's.
    Deeper,
    /// At the same depth, where this declaration is `shared` and the other one `instance`.
    InstanceOverShared,
    /// At the same depth otherwise.
    SameLevel,
}

impl OverlapKind {
    pub fn as_str(self) -> &'static str {
        match self {
            OverlapKind::Deeper => "deeper",
            OverlapKind::InstanceOverShared => "instance-over-shared",
            OverlapKind::SameLevel => "same-level",
        }
    }
}

/// Another verb's declaration of a name, on a pattern that overlaps this verb's (ADR-0220).
#[derive(Clone, Debug)]
pub struct DeclarationOverlap {
    pub name: String,
    pub kind: OverlapKind,
    /// The other verb's route, and the policy that decides who is told it. Shared by its entries.
    pub route: std::sync::Arc<str>,
    pub policy: std::sync::Arc<Policy>,
}

/// A name a `props` write may not declare, and the declarations that already cover it.
#[derive(Clone, Debug)]
pub struct RefusedName {
    pub name: String,
    /// The refused declaration is `shared`.
    pub shared: bool,
    pub covered_by: Vec<DeclarationOverlap>,
}

/// What became of a `props` write.
#[derive(Debug)]
pub enum PropsWrite {
    /// Stored, with what the stored declarations overlap at the same depth.
    Saved(Vec<DeclarationOverlap>),
    /// Nothing was stored.
    Refused(Vec<RefusedName>),
    /// Nothing was stored: a closed declaration would go while objects it may cover are stored. Holds the detail.
    Closed(String),
}

/// Which accessor a read-boundary advisory is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessorVerb {
    Get,
    List,
}

/// What the advisory's object read was taken from: the object the accessor is deployed on, or the
/// baseline of an instance created without its own `$policy`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessorTarget {
    Object,
    Instance,
}

/// What `GET /act/<obj>?meta=policy` answers from, all resolved in one walk.
#[derive(Debug)]
pub struct PolicyReadback {
    /// The object's own owner, whoever governs it.
    pub owner: String,
    pub record: ObjectPolicyRecord,
    /// `Some("self"|"default"|<anchor-path>)` under policy inheritance (ADR-0062), `None` with it off.
    pub source: Option<String>,
    /// The folder that hands reading down to the object (ADR-0226).
    pub read_from: Option<String>,
}

/// What the object-level gates would decide for one principal now, before any bound the request's own
/// credential adds (`GET /act/<obj>?meta=access`). The read gate has already admitted the caller, so `read`
/// is always `true`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectAccess {
    pub read: bool,
    pub write: bool,
    pub delete: bool,
    pub manage: bool,
}

/// An accessor whose `execute` is narrower than the object read it fronts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccessorAdvisory {
    pub verb: AccessorVerb,
    pub target: AccessorTarget,
}

impl AccessorAdvisory {
    /// The `Restact-Warning` member. A fixed string per case: nothing request-derived reaches a header.
    pub fn header_member(&self) -> &'static str {
        match (self.verb, self.target) {
            (AccessorVerb::Get, AccessorTarget::Object) => "accessor-read-boundary;verb=get;target=object",
            (AccessorVerb::Get, AccessorTarget::Instance) => "accessor-read-boundary;verb=get;target=instance",
            (AccessorVerb::List, AccessorTarget::Object) => "accessor-read-boundary;verb=list;target=object",
            (AccessorVerb::List, AccessorTarget::Instance) => "accessor-read-boundary;verb=list;target=instance",
        }
    }
}
