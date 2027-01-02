//! The deploy pipeline and source-language runtime registration.
//!
//! Deploying a verb from a wasm component (`deploy`) or from interpreted source
//! bound to a shared runner (`deploy_source`, ADR-0024) — validate, enforce the
//! import allow-list, content-address, persist, and index — plus registering a
//! shared interpreter runtime and the compile-only source validation it runs.

use super::*;
use crate::registry::HeldGrants;

/// The import a link failure names: the backticked instance after "component imports instance",
/// plus the member after "instance export" when the linker names one. The whole message when it
/// has neither.
pub(super) fn unlinked_import(text: &str) -> String {
    fn quoted<'a>(text: &'a str, after: &str) -> Option<&'a str> {
        let rest = &text[text.find(after)? + after.len()..];
        let rest = rest.strip_prefix(" `")?;
        rest.split('`').next()
    }
    match quoted(text, "component imports instance") {
        Some(iface) => match quoted(text, "instance export") {
            Some(f) => format!("{iface} (function '{f}')"),
            None => iface.to_string(),
        },
        None => text.to_string(),
    }
}

/// Reject a reserved representation-accessor name deployed with the wrong kind
/// (ADR-0031): `get`/`list` must be functions, `create`/`update`/`set`/`delete`
/// actions. A non-accessor (application) verb name is unconstrained. This is what
/// makes on-by-default accessor dispatch safe — a `get` verb is guaranteed to be
/// the GET-safe function the dispatcher invokes.
fn validate_accessor_kind(route: &str, kind: VerbKind) -> std::result::Result<(), DeployError> {
    let (_object_path, verb) = split_route(route);
    if let Some(required) = accessor_required_kind(verb) {
        if kind != required {
            return Err(DeployError::InvalidAccessor(format!(
                "accessor '{verb}' must be a {} (got {})",
                required.as_str(),
                kind.as_str()
            )));
        }
    }
    // Hook names (ADR-0035; every `on` + uppercase name) are side-effecting → must be actions.
    if is_hook_name(verb) && kind != VerbKind::Action {
        return Err(DeployError::InvalidAccessor(format!(
            "'{verb}' is a lifecycle hook name and must be an action (got {})",
            kind.as_str()
        )));
    }
    Ok(())
}

/// Validate a verb NAME against the draft §Addressing grammar (`lalpha *( ALPHA /
/// DIGIT )` — lowercase start, then ASCII alphanumerics): camelCase, no separators,
/// braces, or other characters (M17). This keeps a deployed name from making the
/// host's own discovery document violate the x-restact schema, and it covers the
/// reserved accessor/hook names too (`get`/`onCreate`/… all match the grammar;
/// their KIND is checked separately by `validate_accessor_kind`).
fn validate_verb_name(route: &str) -> std::result::Result<(), DeployError> {
    let (_object_path, verb) = split_route(route);
    if !is_verb_name(verb) {
        return Err(DeployError::InvalidAccessor(format!(
            "verb name '{verb}' is not a valid identifier (camelCase: [a-z][a-zA-Z0-9]*)"
        )));
    }
    Ok(())
}

/// Function purity (C2 / draft §HTTP Method Semantics: "a function MUST NOT invoke
/// an action"): a `function` may declare calls only to other functions. Reject a
/// `function` whose declared call graph names a CURRENTLY-DEPLOYED action — so the
/// discovery call graph a function advertises stays function-only (the x-restact
/// schema enforces this), and the contradiction is caught fast at deploy rather
/// than only at the runtime compose refusal in `invoke_core`. A callee declared
/// before it exists, or one later redeployed as an action, is still caught at
/// runtime; the full per-edge-kind call-graph model is M11. On a multi-node coordinator the
/// registry may also lag a peer's deploy; the runtime refusal is the guarantee.
fn validate_function_call_edges(
    registry: &Registry,
    kind: VerbKind,
    allowed_calls: &HashSet<String>,
) -> std::result::Result<(), DeployError> {
    if kind != VerbKind::Function {
        return Ok(());
    }
    for callee in allowed_calls {
        let (op, v) = split_route(callee);
        if let Some(dv) = registry.resolve(op, v) {
            if dv.kind == VerbKind::Action {
                return Err(DeployError::InvalidCallGraph(format!(
                    "a function may not declare a call to the action '{callee}'"
                )));
            }
        }
    }
    Ok(())
}

/// The `request` and `response` imports do not make a verb an HTTP one; its deployment does (ADR-0161 D2).
fn validate_http_imports(imports: &[String], is_http: bool) -> std::result::Result<(), DeployError> {
    match imports.iter().find(|i| is_http_import(i)) {
        Some(bad) if !is_http => Err(DeployError::InvalidInput(InputRefusal::new(
            ParamCause::Always("http"),
            format!("the component imports {bad} but is deployed without the http parameter (http=true)"),
        ))),
        _ => Ok(()),
    }
}

/// An HTTP verb composes functions only (ADR-0161 D7): a declared call to a deployed action, or
/// a `*:` pattern, is refused. A function is already held to this by the checks above.
fn validate_http_calls(
    registry: &Registry,
    is_http: bool,
    allowed_calls: &HashSet<String>,
) -> std::result::Result<(), DeployError> {
    if !is_http {
        return Ok(());
    }
    for callee in allowed_calls {
        if callee.starts_with('*') {
            return Err(DeployError::InvalidCallGraph(format!(
                "an HTTP verb may not declare the dynamic call pattern '{callee}'"
            )));
        }
        let (op, v) = split_route(callee);
        if registry.resolve(op, v).is_some_and(|dv| dv.kind == VerbKind::Action) {
            return Err(DeployError::InvalidCallGraph(format!(
                "an HTTP verb may not declare a call to the action '{callee}'"
            )));
        }
    }
    Ok(())
}

/// D4 (ADR-0095): a `function` MUST NOT import the `llm` typed-connector
/// interface — `llm.complete` is EFFECTFUL BY CONSTRUCTION (it spends money, is
/// non-deterministic, and leaves the prompt with a counterparty), so no
/// connector `purity` member can make it safe for a `function` (a `GET`,
/// cacheable, side-effect-free by the draft's §HTTP Method Semantics). This is
/// checked against the DECLARED import set — same shape as
/// [`validate_function_call_edges`] above, and for the same reason: catching
/// the contradiction at deploy rather than leaving it to the runtime
/// `forbidden-side-effect` refusal alone (`llm::Host::complete`'s own
/// belt-and-braces check). That runtime check is unreachable in practice FOR A
/// WASM-COMPONENT VERB, since this function already refuses it at deploy — but
/// NOT for a source-language (script) verb: `deploy_source`'s exemption below
/// (see its own scope note) means there is no deploy-time refusal for that
/// verb class at all, so `llm_refusal`'s runtime purity arm (`wasm_exec.rs`,
/// ordered AHEAD of the grant check as of fix round 1/I-1) is the D4.1
/// PRODUCER for it. ADR-0095 D4 records this split: the
/// deploy-time (400) half is a wasm-component-only mechanism by construction
/// (a source verb cannot declare an import individually), the runtime (403)
/// half covers both verb classes.
///
/// Scope note (resolved in fix round 1): only
/// [`WasmtimeExecutor::deploy`]'s wasm-component path calls this.
/// `deploy_source`'s `imports` are the SHARED script runner's declared
/// imports (its world is the superset), not this verb's own — the rebuilt
/// runner DOES import `llm` today, and applying this same
/// declared-import check to `deploy_source` would refuse EVERY function-kind
/// source-language verb outright, not just ones that actually call
/// `llm.complete`. The resolution is NOT a deploy-time check for that verb
/// class at all (ADR-0095 D4): the deploy-time (400) half of
/// D4.1 is recorded as a wasm-component-only mechanism, and the runtime
/// (403) half — `llm_refusal`'s purity arm, ordered ahead of the grant check
/// — is the sole D4.1 producer for a source-language `function`/`view`
/// instead.
fn validate_function_llm_purity(kind: VerbKind, imports: &[String]) -> std::result::Result<(), DeployError> {
    if kind == VerbKind::Function && declares_llm(imports) {
        return Err(DeployError::FunctionEffectfulImport(
            "a function may not import the effectful rest-act:plugin/llm typed-connector \
             interface; deploy it as an action, or drop the llm import"
                .to_string(),
        ));
    }
    Ok(())
}

/// The effective `llm` grant: declared by the deployment, imported by the code (or shared runner), and never
/// for a `function` (ADR-0095 D4). Applied at deploy and again when a stored record is indexed.
pub(crate) fn effective_llm_grant(kind: VerbKind, imports: &[String], grant_llm: bool) -> bool {
    declares_llm(imports) && grant_llm && kind != VerbKind::Function
}

/// The effective `event` grant: `held` (declared, and imported by the code) and never for a `function`, which
/// may not publish. The stored declaration is unchanged, so a redeploy as an action gets it back.
pub(crate) fn effective_event_grant(kind: VerbKind, held: bool) -> bool {
    held && kind != VerbKind::Function
}

/// Validate any `*:<verbName>` compose patterns in the declared call list
/// (ADR-0043). A token starting with `*` must be exactly the supported
/// whole-path wildcard form, and a `function` may not declare one at all —
/// a dynamic edge can't be statically checked by `validate_function_call_edges`,
/// so the purity contradiction (C2) is rejected up front rather than left to
/// the runtime function→action refusal alone.
fn validate_call_patterns(kind: VerbKind, allowed_calls: &HashSet<String>) -> std::result::Result<(), DeployError> {
    for callee in allowed_calls {
        // Any token CONTAINING a `*` is held to the pattern grammar — a partial
        // glob like `rooms/*:accept` would otherwise be stored as a dead literal
        // edge that never matches, advertised confusingly in the call graph.
        if !callee.contains('*') {
            continue;
        }
        if !is_valid_call_pattern(callee) {
            return Err(DeployError::InvalidCallGraph(format!(
                "invalid compose pattern '{callee}' (the only pattern form is '*:<verbName>')"
            )));
        }
        if kind == VerbKind::Function {
            return Err(DeployError::InvalidCallGraph(format!(
                "a function may not declare the dynamic call pattern '{callee}' \
                 (a wildcard edge cannot be statically checked function-only)"
            )));
        }
    }
    Ok(())
}

/// The `invokerVia` list a write records (ADR-0084 rule 7): the one a policy write sets, else the stored
/// definition's, so a definition new at its route starts with none.
fn invoker_via_of(edges: &EdgeKinds, prior: Option<&DeploymentRecord>) -> Vec<String> {
    match edges {
        EdgeKinds::Keep(_, _, Some(set)) => set.clone(),
        _ => prior.map(|r| r.invoker_via.clone()).unwrap_or_default(),
    }
}

/// ADR-0109 D9: the provenance of the version this write deploys. `via` is the
/// actor of the delegated credential that performed it; `version` is the
/// delegation the CODE was written under -- the writer's own, or, for a
/// rollback, the target entry's, so the version keeps its origin.
fn set_version_provenance(rec: &mut DeploymentRecord, ctx: &crate::store::StampCtx) {
    rec.delegation.prov = crate::store::VersionProvenance {
        via: ctx.via.as_ref().map(|d| d.actor.clone()),
        version: match &ctx.rollback_of {
            Some(target) => target.clone(),
            None => ctx.via.clone(),
        },
    };
}

/// ADR-0109 D6 c: decide the elevated-code stamp of the record just built (its
/// provenance and history already advanced). `elevated` is "runs as its owner,
/// or is a lifecycle hook".
fn apply_stamp(
    rec: &mut DeploymentRecord,
    prior: Option<&DeploymentRecord>,
    writer: Option<&str>,
    ctx: &crate::store::StampCtx,
) {
    let (_, verb) = split_route(&rec.route);
    let elevated = rec.runs_as_owner || is_lifecycle_hook(verb);
    rec.delegation.stamp = crate::store::next_stamp(
        prior.and_then(|p| p.delegation.stamp.as_ref()),
        // The owner of the pre-write record: "a non-delegated credential of the
        // verb's owner makes any stamping write" (D6 c). Ownership is fixed
        // (ADR-0111), so a write cannot give the verb away and this is the owner at
        // any time. A first deploy has no prior.
        prior.map_or(rec.owner.as_str(), |p| p.owner.as_str()),
        writer.unwrap_or("anonymous"),
        elevated,
        ctx,
    );
}

/// The outcome of the lock-free half of a deploy (see
/// [`WasmtimeExecutor::prepare_deploy`]): the validated, compiled code, held until
/// the commit half persists it. Opaque to callers.
pub struct PreparedDeploy(Prepared);

enum Prepared {
    Wasm { pre: Option<VerbPre>, imports: Vec<String>, charge: u64 },
    Source { runtime: ScriptRuntime },
}

/// A code replacement compiled ahead of the lock that serializes it (see
/// [`WasmtimeExecutor::prepare_replace`]): the outcome of the lock-free half, tagged with what it
/// was computed from. The commit uses it only when the verb's registration still matches the
/// tag; otherwise it prepares again.
pub struct PreparedReplace(ReplaceKind);

enum ReplaceKind {
    /// Prepared in this process, ahead of the locks (source code, or a host that compiles in-process).
    Prepared { key: ReplaceKey, result: std::result::Result<PreparedDeploy, DeployError> },
    /// Compiled under the compile scheduler from bytes with this sha256; only the option and import checks
    /// are left for the commit, so a registration change does not recompile (ADR-0164 D4).
    Compiled { sha256: String, outcome: std::result::Result<crate::compile_cache::Loaded, DeployError> },
    /// The write was planned and carries nothing: a gate refused it then, or it is source.
    NoPlan,
    /// A rollback the plan found no component for. A component target compiles nothing at the commit.
    Unplanned,
    /// The stored code the plan named (this sha256) was gone once the slot was held. The commit re-checks the
    /// history and the blob and compiles nothing.
    Recheck { sha256: String },
}

/// The answer for a write whose carried result does not fit the verb as the commit finds it. The retry
/// compiles under the scheduler; the commit never compiles under its locks.
pub(crate) const WRITE_RACE_DETAIL: &str = "the verb changed while this write was being prepared; retry";

/// A rollback or a policy write stores a verb again. One removed since its plan stays removed on a route that
/// takes no new verb (ADR-0234).
fn refuse_restoring_removed(
    route: &str,
    stamp: &crate::store::StampCtx,
    prior: Option<&DeploymentRecord>,
) -> std::result::Result<(), DeployError> {
    let restores = stamp.rollback_of.is_some() || matches!(stamp.authored, crate::store::Authored::Nothing);
    if restores && prior.is_none() && crate::write_rules::hidden_route(route) {
        return Err(DeployError::Busy(WRITE_RACE_DETAIL.to_string()));
    }
    Ok(())
}

impl PreparedReplace {
    /// A component compiled (or refused) under the scheduler from the bytes whose sha256 is `sha256`.
    pub(crate) fn compiled(
        sha256: String,
        outcome: std::result::Result<crate::compile_cache::Loaded, DeployError>,
    ) -> Self {
        PreparedReplace(ReplaceKind::Compiled { sha256, outcome })
    }

    /// The write went through the plan and nothing was carried.
    pub(crate) fn no_plan() -> Self {
        PreparedReplace(ReplaceKind::NoPlan)
    }

    /// Whether the write went through the scheduler's plan (so the commit must not compile).
    pub(crate) fn planned(&self) -> bool {
        !matches!(self.0, ReplaceKind::Prepared { .. } | ReplaceKind::Unplanned)
    }

    /// A rollback the plan found no component for (ADR-0164 D3).
    pub(crate) fn unplanned() -> Self {
        PreparedReplace(ReplaceKind::Unplanned)
    }

    /// The plan's stored code was gone at the grant; the commit decides what that means.
    pub(crate) fn recheck(sha256: String) -> Self {
        PreparedReplace(ReplaceKind::Recheck { sha256 })
    }

    /// The sha256 of the stored code whose bytes were gone at the plan's grant, for a re-check hint.
    pub(crate) fn recheck_sha256(&self) -> Option<&str> {
        match &self.0 {
            ReplaceKind::Recheck { sha256 } => Some(sha256),
            _ => None,
        }
    }
}

#[derive(PartialEq, Eq)]
struct ReplaceKey {
    want_wasm: bool,
    content_sha256: String,
    kind: VerbKind,
    allowed_calls: Vec<String>,
    source_media_type: String,
}

impl ReplaceKey {
    fn new(want_wasm: bool, bytes: &[u8], opts: &DeployOptions) -> Self {
        let mut allowed_calls: Vec<String> = opts.allowed_calls.iter().cloned().collect();
        allowed_calls.sort();
        ReplaceKey {
            want_wasm,
            content_sha256: crate::store::sha256_hex(bytes),
            kind: opts.kind,
            allowed_calls,
            source_media_type: opts.source_media_type.clone(),
        }
    }
}

thread_local! {
    /// The fuel the validation work of the current request spent on this thread, `None` while no
    /// validation has started. Preparation notes it when the work begins (the compile of a
    /// component, the validation run of a source) and again with the fuel the run consumed (the amounts add up, so a re-prepared replacement pays for both validations), so
    /// the management plane can charge a request that ran validation whatever its outcome
    /// (restact#541). One request runs on one thread from [`begin_validation_ledger`] to
    /// [`take_validation_spend`].
    static VALIDATION_SPEND: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// The fuel the last validation run on this thread consumed, as `run_runtime` measured it from the store, so a test can
    /// compare the ledger with each run's own charge.
    static LAST_RUN_FUEL: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Start a fresh ledger for the request about to run on this thread.
pub(crate) fn begin_validation_ledger() {
    VALIDATION_SPEND.with(|c| c.set(None));
}

fn note_validation_spend(fuel: u64) {
    VALIDATION_SPEND.with(|c| c.set(Some(c.get().unwrap_or(0).saturating_add(fuel))));
}

/// The fuel validation consumed on this thread since [`begin_validation_ledger`], or `None` when
/// the request was refused before any validation ran. Clears the ledger.
pub(crate) fn take_validation_spend() -> Option<u64> {
    VALIDATION_SPEND.with(|c| c.take())
}

impl WasmtimeExecutor {
    /// The lock-free half of a replacement, for a caller that takes the object and verb locks
    /// before it commits: compile `bytes` against the options the verb is registered with now.
    pub(super) fn prepare_for_replace(
        &self,
        route: &str,
        bytes: &[u8],
        want_wasm: bool,
        opts: &DeployOptions,
    ) -> PreparedReplace {
        PreparedReplace(ReplaceKind::Prepared {
            key: ReplaceKey::new(want_wasm, bytes, opts),
            result: self.prepare_deploy(route, bytes, want_wasm, opts),
        })
    }

    /// The prepared half for `opts`: the caller's `hint` when it was computed from the same
    /// content and registration, else a fresh preparation.
    pub(super) fn prepared_or_fresh(
        &self,
        route: &str,
        bytes: &[u8],
        want_wasm: bool,
        opts: &DeployOptions,
        hint: Option<PreparedReplace>,
    ) -> std::result::Result<PreparedDeploy, DeployError> {
        match hint {
            Some(PreparedReplace(ReplaceKind::Prepared { key, result }))
                if key == ReplaceKey::new(want_wasm, bytes, opts) =>
            {
                result
            }
            Some(PreparedReplace(ReplaceKind::Compiled { sha256, outcome })) if want_wasm => {
                if sha256 != sha256_hex(bytes) {
                    return Err(DeployError::Busy(WRITE_RACE_DETAIL.to_string()));
                }
                self.prepare_wasm_with(route, bytes, opts, Some(outcome?))
            }
            Some(PreparedReplace(ReplaceKind::NoPlan | ReplaceKind::Unplanned | ReplaceKind::Recheck { .. }))
                if want_wasm =>
            {
                Err(DeployError::Busy(WRITE_RACE_DETAIL.to_string()))
            }
            _ => self.prepare_deploy(route, bytes, want_wasm, opts),
        }
    }

    /// The prepared half of a policy write from its plan: the carried component, if it was compiled from the
    /// stored code the record names now. Anything else is the write's race.
    pub(super) fn prepared_for_stored(
        &self,
        route: &str,
        sha256: &str,
        opts: &DeployOptions,
        hint: PreparedReplace,
    ) -> std::result::Result<PreparedDeploy, DeployError> {
        match hint.0 {
            ReplaceKind::Compiled { sha256: planned, outcome } if planned == sha256 => {
                self.prepare_wasm_with(route, &[], opts, Some(outcome?))
            }
            _ => Err(DeployError::Busy(WRITE_RACE_DETAIL.to_string())),
        }
    }

    /// Deploy a verb from its component `wasm` bytes under route id `route`
    /// (e.g. `docs/{id}:wordCount`): validate (compile), enforce the import
    /// allow-list, persist (content-addressed blob + record), and index it.
    #[cfg(test)]
    pub fn deploy(
        &self,
        route: &str,
        wasm: &[u8],
        opts: DeployOptions,
    ) -> std::result::Result<DeployInfo, DeployError> {
        let prepared = self.prepare_deploy(route, wasm, true, &opts)?;
        self.commit_deploy(route, wasm, prepared, opts)
    }

    /// The slow, lock-free half of a deploy: every refusal that depends only on the
    /// uploaded bytes and the declared options (name, kind, call edges, compile,
    /// import allow-list, runtime parse), with no store write and no registry
    /// change. [`Self::commit_deploy`] finishes it; a caller that serializes the
    /// commit against other writers does the slow work here, outside its locks.
    pub fn prepare_deploy(
        &self,
        route: &str,
        bytes: &[u8],
        want_wasm: bool,
        opts: &DeployOptions,
    ) -> std::result::Result<PreparedDeploy, DeployError> {
        if want_wasm {
            self.prepare_wasm(route, bytes, opts)
        } else {
            self.prepare_source(route, bytes, opts, None, self.ctx.validate_wall_ms)
        }
    }

    /// The short half of a deploy: persist the content-addressed code and the
    /// deployment record, then index the route. Re-checks the cheap registry-dependent
    /// validations, since the registry may have changed since [`Self::prepare_deploy`].
    pub fn commit_deploy(
        &self,
        route: &str,
        bytes: &[u8],
        prepared: PreparedDeploy,
        opts: DeployOptions,
    ) -> std::result::Result<DeployInfo, DeployError> {
        self.commit_deploy_with(route, bytes, prepared, opts, EdgeKinds::Record, None)
    }

    /// [`Self::commit_deploy`] with the edge-kind mode: a write that carries code or declarations records
    /// the kinds, one that only restates the stored verb (a policy write) keeps them (ADR-0043). `inherited`
    /// marks an override: the grant decisions it starts from, at a route that must hold no record yet.
    pub(super) fn commit_deploy_with(
        &self,
        route: &str,
        bytes: &[u8],
        prepared: PreparedDeploy,
        opts: DeployOptions,
        edges: EdgeKinds,
        inherited: Option<HeldGrants>,
    ) -> std::result::Result<DeployInfo, DeployError> {
        match prepared {
            PreparedDeploy(Prepared::Wasm { pre, imports, charge }) => {
                // Again: a redeploy may keep its declaration from the stored verb, which can change after the prepare.
                validate_http_imports(&imports, opts.http.is_some())?;
                self.commit_wasm(route, sha256_hex(bytes), Some(bytes), pre, charge, imports, opts, edges, inherited)
            }
            PreparedDeploy(Prepared::Source { runtime }) => {
                self.commit_source(route, bytes, runtime, opts, edges, inherited)
            }
        }
    }

    /// The action-call set (ADR-0043) and the owner each exact edge reaches (ADR-0197), from one resolve per edge; a
    /// pattern or an unresolved edge pins no one, and `Keep` carries both stored values forward.
    fn edge_records(
        &self,
        kind: VerbKind,
        allowed_calls: &HashSet<String>,
        edges: EdgeKinds,
    ) -> (HashSet<String>, std::collections::BTreeMap<String, String>) {
        match edges {
            EdgeKinds::Keep(kept, owners, _) => (
                if kind == VerbKind::Action {
                    kept.into_iter().filter(|c| allowed_calls.contains(c)).collect()
                } else {
                    HashSet::new()
                },
                owners.into_iter().filter(|(c, _)| allowed_calls.contains(c)).collect(),
            ),
            EdgeKinds::Record => {
                let mut actions = HashSet::new();
                let mut owners = std::collections::BTreeMap::new();
                for edge in allowed_calls {
                    if edge.contains('*') {
                        if kind == VerbKind::Action {
                            actions.insert(edge.clone());
                        }
                        continue;
                    }
                    let (op, v) = split_route(edge);
                    match crate::wasm_exec::resolve_route_def(&self.ctx.registry, op, v) {
                        Ok((dv, _, _)) => {
                            owners.insert(edge.clone(), dv.policy.owner.clone());
                            if kind == VerbKind::Action && dv.kind != VerbKind::Function {
                                actions.insert(edge.clone());
                            }
                        }
                        Err(_) if kind == VerbKind::Action => {
                            actions.insert(edge.clone());
                        }
                        Err(_) => {}
                    }
                }
                (actions, owners)
            }
        }
    }

    /// The refusals that need no bytes and so cost no compile: the name, the kind and the call edges.
    pub(crate) fn precheck_deploy(&self, route: &str, opts: &DeployOptions) -> std::result::Result<(), DeployError> {
        let kind = opts.kind;
        let allowed_calls = &opts.allowed_calls;
        validate_verb_name(route)?;
        validate_accessor_kind(route, kind)?;
        validate_function_call_edges(&self.ctx.registry, kind, allowed_calls)?;
        validate_call_patterns(kind, allowed_calls)?;
        validate_http_calls(&self.ctx.registry, opts.http.is_some(), allowed_calls)
    }

    fn prepare_wasm(
        &self,
        route: &str,
        wasm: &[u8],
        opts: &DeployOptions,
    ) -> std::result::Result<PreparedDeploy, DeployError> {
        self.prepare_wasm_with(route, wasm, opts, None)
    }

    /// [`Self::prepare_wasm`], with `compiled` when the compile already ran under the scheduler.
    pub(crate) fn prepare_wasm_with(
        &self,
        route: &str,
        wasm: &[u8],
        opts: &DeployOptions,
        compiled: Option<crate::compile_cache::Loaded>,
    ) -> std::result::Result<PreparedDeploy, DeployError> {
        let kind = opts.kind;
        self.precheck_deploy(route, opts)?;
        let (component, imports, charge) = match compiled {
            Some((c, census)) => {
                let imports = self.import_names(&c);
                let charge = component_charge::component_charge(&c, &census);
                (c, imports, charge)
            }
            None => {
                // Past the cheap name and call-graph checks: the compile below is validation work.
                note_validation_spend(0);
                // Validate + introspect the component.
                self.compile_code(wasm)?
            }
        };
        // Deny-by-default import allow-list.
        if let Err(bad) = check_imports(&imports) {
            return Err(DeployError::DisallowedImport(bad));
        }
        // D8 (ADR-0095), last sentence: "A component importing `llm` on a
        // host without the token is refused at upload (`disallowed-import`,
        // the registry's standing rule)." `check_imports` above is a static,
        // host-state-free allow-list (`llm` is always in it — the host
        // always LINKS the interface); THIS check is the host-state-aware
        // half, reading the SAME predicate discovery's `llm-connector` token
        // uses (`egress::llm_connector_available`) so an upload can never
        // succeed for an import the discovery document says this host does
        // not support, or vice versa. Wasm-COMPONENT verbs only — mirrors
        // `validate_function_llm_purity` just below's own scope note:
        // `deploy_source`'s declared imports are the shared script runner's
        // world SUPERSET, not this verb's own, so applying an import-level
        // refusal there would refuse EVERY script verb outright on a
        // token-less host, not just ones that import `llm` (ADR-0095
        // D4's precedent). Ahead of the D4 function-purity
        // check below: on a token-less host EVERY kind is refused for this
        // import, not just `function`.
        if declares_llm(&imports) && !crate::egress::llm_connector_available(self.ctx.egress_config()) {
            let bad = imports
                .iter()
                .find(|i| is_interface(i, "rest-act:plugin/llm"))
                .cloned()
                .unwrap_or_else(|| "rest-act:plugin/llm".to_string());
            return Err(DeployError::DisallowedImport(bad));
        }
        // `object.delete` and `object.delete-at` belong to feature `object-delete`: a component importing either is
        // refused on a host without it, by the same capability flag discovery's token reads. The interface is
        // always linked, so only the function names tell. Wasm components only, as for `llm` above.
        if !self.ctx.object_delete_supported {
            if let Some(bad) = self.function_import(&component, "rest-act:plugin/object", &["delete", "delete-at"]) {
                return Err(DeployError::DisallowedImport(bad));
            }
        }
        // ADR-0161 D2/D6: `request` and `response` are granted only while this host advertises
        // `verb-http-handler`. Wasm components only: a script verb's declared imports are the
        // shared runner's superset world.
        if let Some(bad) = imports.iter().find(|i| is_http_import(i)) {
            if !self.http_handlers_advertised() {
                return Err(DeployError::DisallowedImport(bad.clone()));
            }
        }
        validate_http_imports(&imports, opts.http.is_some())?;
        // D4 (ADR-0095): a function may not even DECLARE the effectful `llm`
        // typed-connector import — checked against the DECLARED set, beside
        // `validate_function_call_edges` above (same purity-contradiction shape,
        // caught fast at deploy rather than left to the runtime refusal alone).
        validate_function_llm_purity(kind, &imports)?;
        let pre = self.link_check(&component, &imports)?;
        Ok(PreparedDeploy(Prepared::Wasm { pre, imports, charge }))
    }

    /// The first of `functions` that `component` imports from `interface`, named as a link failure names it.
    fn function_import(&self, component: &Component, interface: &str, functions: &[&str]) -> Option<String> {
        use wasmtime::component::types::ComponentItem;
        let engine = &self.ctx.engine;
        component.component_type().imports(engine).find_map(|(name, item)| {
            if !is_interface(name, interface) {
                return None;
            }
            let ComponentItem::ComponentInstance(inst) = item.ty else { return None };
            let found = inst.exports(engine).map(|(n, _)| n.to_string()).find(|n| functions.contains(&n.as_str()));
            found.map(|f| format!("{name} (function '{f}')"))
        })
    }

    /// Whether the advertised set carries the HTTP-handler token, the predicate that answers a
    /// verb requiring it `501` (ADR-0161 D3).
    fn http_handlers_advertised(&self) -> bool {
        self.advertised_features().is_some_and(|a| a.contains(crate::http_verb::TOKEN_HANDLERS))
    }

    /// Link `component` against the host's world. An import the host does not provide is refused
    /// (`disallowed-import`, naming it), and so is a component that links but lacks the world's
    /// `invoke` export (`invalid-component`). On success the pre-instantiation is returned so the
    /// caller can warm the cache without linking twice.
    fn link_check(
        &self,
        component: &Component,
        imports: &[String],
    ) -> std::result::Result<Option<VerbPre>, DeployError> {
        // The linker accepts an import whose instance type is empty even when the host defines
        // nothing under that name, so an unknown host interface is refused here by name.
        if let Some(i) = undefined_host_interface(imports) {
            return Err(DeployError::DisallowedImport(i));
        }
        let ip = self.ctx.linker.instantiate_pre(component).map_err(|e| {
            // The linker names the instance it could not satisfy (and the function, when the
            // instance exists but a member does not match) in backticks.
            let text = format!("{e:#}");
            DeployError::DisallowedImport(unlinked_import(&text))
        })?;
        let pre = PluginObjectComposeEventLlmHttpHandlerPre::new(ip)
            .map_err(|e| DeployError::invalid_component("the component does not implement the verb world: ", &e))?;
        Ok(Some(Arc::new(pre)))
    }

    /// [`Self::commit_deploy`] for code the store already holds under `sha256` (a policy write): no bytes are
    /// read or written, so the commit holds no blob and the record keeps pointing at the blob it had.
    pub(crate) fn commit_deploy_stored(
        &self,
        route: &str,
        sha256: &str,
        prepared: PreparedDeploy,
        opts: DeployOptions,
        edges: EdgeKinds,
    ) -> std::result::Result<DeployInfo, DeployError> {
        match prepared {
            PreparedDeploy(Prepared::Wasm { pre, imports, charge }) => {
                self.commit_wasm(route, sha256.to_string(), None, pre, charge, imports, opts, edges, None)
            }
            PreparedDeploy(Prepared::Source { .. }) => {
                Err(DeployError::Internal("a stored-code commit takes a component".into()))
            }
        }
    }

    #[allow(clippy::too_many_arguments)] // the persisted-code inputs, the charge and the edge mode are one commit
    fn commit_wasm(
        &self,
        route: &str,
        sha256: String,
        wasm: Option<&[u8]>,
        pre: Option<VerbPre>,
        charge: u64,
        imports: Vec<String>,
        opts: DeployOptions,
        edges: EdgeKinds,
        inherited: Option<HeldGrants>,
    ) -> std::result::Result<DeployInfo, DeployError> {
        let DeployOptions {
            kind,
            limits,
            allowed_calls,
            source_media_type,
            policy,
            grant_compose,
            grant_data,
            grant_event,
            grant_llm,
            produces,
            description,
            requires,
            schemas,
            runs_as_owner,
            invoker_grant,
            paused,
            deployed_by,
            http,
            stamp: stamp_ctx,
        } = opts;
        // The server stamps the tokens the shape implies; a deployer cannot remove them (ADR-0161 D4).
        let requires = crate::http_verb::stamped(&requires, http.as_ref());
        validate_verb_name(route)?;
        validate_accessor_kind(route, kind)?;
        validate_function_call_edges(&self.ctx.registry, kind, &allowed_calls)?;
        validate_call_patterns(kind, &allowed_calls)?;
        validate_http_calls(&self.ctx.registry, http.is_some(), &allowed_calls)?;
        // The record keeps what the deployment declared (`grant_*`); a grant can only WITHHOLD a
        // capability the component imports, so the effective one is that AND the imports, and a later
        // code replacement that changes the imports re-derives it from the declaration. The D4 check
        // above (ADR-0095) already refuses a `function` that imports llm.
        let granted_compose = declares_compose(&imports) && grant_compose;
        let granted_data = declares_data(&imports) && grant_data;
        let granted_event = effective_event_grant(kind, declares_event(&imports) && grant_event);
        let granted_llm = effective_llm_grant(kind, &imports, grant_llm);
        crate::http_verb::check_record(
            route,
            matches!(kind, VerbKind::Action),
            http.as_ref(),
            &requires,
            &policy.execute,
            &policy.owner,
            granted_llm && http.as_ref().is_some_and(|h| h.verify.is_some()),
        )
        .map_err(DeployError::InvalidInput)?;

        // The record previously stored at THIS exact route, if any (ADR-0089's
        // extension of the pre-existing `prior_props` hook — the one cross-deploy
        // state carry that already existed): preserves any data-property
        // declarations set out-of-band through `set_properties`, AND is the
        // input `apply_history` below compares this deploy's effective hash
        // triple against to decide whether to push a history entry.
        // restact#279 fix round 3: ONE canonical store key -- lookup, write and
        // notify all use the registry's spelling, never the raw string a deployer sent.
        let store_route = crate::registry::canonical_route(route);
        // A failed read is a refusal, never "no record": a creating write would name this writer as the author of everything.
        let prior_rec: Option<DeploymentRecord> = match self.store.deployment(&store_route) {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(target: crate::telemetry::facade::TARGET_MGMT, "deploy: the verb's record could not be read: {e}");
                return Err(DeployError::Unavailable(
                    "the verb's record could not be read from the store; retry".into(),
                    Retry::Invited,
                ));
            }
        };
        // An override only creates: a record here means the checks that allowed it no longer hold.
        if inherited.is_some() && prior_rec.is_some() {
            return Err(DeployError::Busy(WRITE_RACE_DETAIL.to_string()));
        }
        refuse_restoring_removed(route, &stamp_ctx, prior_rec.as_ref())?;
        // The record holds a grant decision for each capability some deployment's code declared (ADR-0205).
        let held = prior_rec.as_ref().map(held_grants).or(inherited).unwrap_or_default().union(declared_caps(&imports));
        let prior_props: Vec<PropertyDefRecord> = prior_rec
            .as_ref()
            .map(|r| {
                // ADR-0111 F5: a legacy stored `$`- or `@`-named declaration stays inert across redeploys.
                r.data_properties
                    .iter()
                    .filter(|p| !crate::wasm_exec::props::is_reserved_property(&p.name))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        // Persist: content-addressed blob + deployment record.
        let mut calls: Vec<String> = allowed_calls.iter().cloned().collect();
        calls.sort();
        let invoker_via = invoker_via_of(&edges, prior_rec.as_ref());
        let (action_calls, call_owners) = self.edge_records(kind, &allowed_calls, edges);
        let mut recorded_actions: Vec<String> = action_calls.iter().cloned().collect();
        recorded_actions.sort();
        let mut rec = DeploymentRecord {
            route: store_route.clone(),
            kind,
            sha256: sha256.clone(),
            fuel: limits.fuel,
            memory_bytes: limits.memory_bytes,
            wall_clock_ms: limits.wall_clock_ms,
            allowed_calls: calls,
            action_calls: recorded_actions,
            call_owners: call_owners.clone(),
            source_media_type: source_media_type.to_string(),
            created_at_unix: now_unix(),
            owner: policy.owner.clone(),
            read: render_subjects(&policy.read),
            execute: render_subjects(&policy.execute),
            write: render_subjects(&policy.write),
            granted_compose: grant_compose,
            granted_data: grant_data,
            granted_event: grant_event,
            granted_llm: grant_llm,
            grants_held: Some(held.names()),
            http: http.clone(),
            produces: produces.clone(),
            description: description.clone(),
            requires: requires.clone(),
            input_schema: schemas.input.as_deref().cloned(),
            output_schema: schemas.output.as_deref().cloned(),
            data_properties: prior_props.clone(),
            imports: imports.clone(),
            source_sha256: None,
            component: true,
            runs_as_owner,
            invoker_grant,
            invoker_via: invoker_via.clone(),
            paused,
            deployed_by: None,
            first_deployed_at_unix: None,
            code_deployed_at_unix: None,
            history: Vec::new(),
            delegation: Default::default(),
            code_written_by: None,
            code_full_authority: false,
            code_written_delegated: false,
            declarations_written_by: None,
            props_written_by: None,
        };
        // ADR-0109 D6 c / D9: the version's provenance is set BEFORE the history
        // push (so the entry it supersedes keeps ITS provenance), and the stamp
        // is decided AFTER it, once the final owner and kind are known.
        set_version_provenance(&mut rec, &stamp_ctx);
        let writer = deployed_by.clone();
        rec.apply_history(prior_rec.as_ref(), deployed_by);
        rec.apply_writers(prior_rec.as_ref(), stamp_ctx.authored, writer.as_deref(), stamp_ctx.via.is_some());
        if self.ctx.coordinator.spans_nodes() {
            drop_unstored_history(&*self.store, &mut rec);
        }
        apply_stamp(&mut rec, prior_rec.as_ref(), writer.as_deref(), &stamp_ctx);
        if let Some(wasm) = wasm {
            self.store.put_blob(&sha256, wasm).map_err(|e| DeployError::store(&e))?;
            // `put_blob` writes once, so the record's own code uploaded again must replace damaged bytes. A
            // write that authors no code passes the stored bytes back and has nothing to repair.
            if !matches!(stamp_ctx.authored, crate::store::Authored::Nothing)
                && prior_rec.as_ref().is_some_and(|p| p.source_sha256.is_none() && p.sha256 == sha256)
            {
                self.store.repair_code_blob(&sha256, wasm).map_err(|e| DeployError::store(&e))?;
            }
        }
        crate::http_verb::stamp_record(&mut rec);
        self.store.put_deployment(&rec).map_err(|e| DeployError::store(&e))?;

        // We linked the component to validate it; warm the lazy pre-cache with the result so
        // the first invocation after deploy doesn't recompile (PERF-C2).
        // Charged to the deployer, so one principal's deploys fill its own share first.
        if let Some(pre) = pre.filter(|_| self.ctx.warm_on_deploy) {
            let key = crate::wasm_exec::scoped_load_key().unwrap_or_else(|| deployer_key(writer.as_deref()));
            self.ctx.cache_insert(&sha256, pre, charge, &key);
        }

        // Index in memory.
        let (object_path, verb) = split_route(route);
        let gone = self.ctx.registry.insert(
            object_path,
            verb,
            DeployedVerb {
                sha256: sha256.clone(),
                kind,
                limits,
                imports: imports.clone(),
                allowed_calls,
                action_calls,
                call_owners,
                policy,
                granted_compose,
                granted_data,
                granted_event,
                granted_llm,
                declared: DeclaredGrants {
                    compose: grant_compose,
                    data: grant_data,
                    event: grant_event,
                    llm: grant_llm,
                    held,
                    settled: true,
                },
                source_media_type: source_media_type.to_string(),
                source_sha256: None,
                produces,
                description,
                requires,
                schemas,
                data_properties: prior_props.iter().map(|p| Arc::new(p.to_def())).collect(),
                runs_as_owner,
                invoker_grant,
                invoker_via,
                owner_authored: rec.owner_authored(),
                code_writer: rec.code_writer(),
                anonymous_code: rec.anonymous_code(),
                elevated: rec.delegation.stamp.clone(),
                paused,
                code_fault: None,
                native: None,
                http,
            },
        );
        self.ctx.drop_unreferenced(gone);
        // Tell peer nodes to reload this route (ADR-0050 cross-node control plane).
        // No-op on the single-node coordinator.
        self.ctx.coordinator.notify_registry_change(&store_route);
        Ok(DeployInfo { sha256, imports, script_grants: None })
    }

    /// Run the shared runner component (by content hash) with a framed payload
    /// under default limits, no object data and no granted capabilities — used to
    /// compile-only-validate a source upload (ADR-0024). Validate mode never runs
    /// the script, so the denied caps are belt-and-suspenders; the fuel/epoch/
    /// memory limits bound a pathological parser. Its one frame has the runner's own memories and tables, so it is not
    /// counted in the account's share of the instance pool.
    fn run_runtime(
        &self,
        runner_sha: &str,
        payload: Vec<u8>,
        limits: Limits,
    ) -> (std::result::Result<Vec<u8>, InvokeError>, u64) {
        let pre = match self.ctx.pre_for_sha(runner_sha) {
            Ok(p) => p,
            // A missing runner blob / store read / link failure is the host's fault, not the source's.
            Err(e) => return (Err(InvokeError::Internal(e.to_string())), 0),
        };
        let deadline = (limits.wall_clock_ms / self.ctx.tick_ms).max(1);
        let state = HostState {
            property_refusal: None,
            publisher: Default::default(),
            call_owners: Default::default(),
            wall: WallGuard::default(),
            wasi: super::clocks::verb_wasi_ctx(&self.ctx.wasi_limits),
            table: ResourceTable::new(),
            max_memory: limits.memory_bytes,
            tally: LimitTally::default(),
            oom: false,
            ctx: self.ctx.clone(),
            pool: Arc::new(AtomicU64::new(limits.fuel)),
            // Throwaway (single validate-only call, never shared) — ADR-0095's
            // per-tree call counter, minted fresh like `pool` just above.
            llm_calls: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            tree_deadline: Arc::new(super::TreeDeadline::new(std::time::Duration::from_millis(limits.wall_clock_ms))),
            delegation_refusal: Arc::new(Mutex::new(TreeRefusals::default())),
            call_stack: Arc::new(super::CallStack::new()),
            allowed_calls: HashSet::new(),
            action_calls: HashSet::new(),
            verb: "<validate>".to_string(),
            route_pattern: "<validate>".to_string(),
            // Validation never runs the script and grants no capabilities, so the
            // side-effect gates are unreachable; the most restrictive kind anyway.
            kind: VerbKind::Function,
            principal: Principal::anonymous(),
            invoker: Principal::anonymous(),
            owner: "anonymous".to_string(),
            owner_chain: false,
            lent: false,
            actor: None,
            write_scope: None,
            script_heap: Some(super::frame::SCRIPT_HEAP_BYTES),
            page_divisor: 4,
            http: None,
            invoker_granted: false,
            invoker_chain: InvokerChain::Account,
            definition: Default::default(),
            effective: CapSet { compose: false, data: false, event: false, llm: false },
            own: CapSet { compose: false, data: false, event: false, llm: false },
            fan_out: 0,
            failed_children: Default::default(),
            data: None,
            request: None,
        };
        let (r, store, _) =
            instantiate_and_call(&self.ctx.engine, &pre, state, deadline, self.ctx.tick_ms, limits.fuel, payload);
        // The trusted runner calls constantly, so a trap's stale gap is small and the flat deploy cost absorbs it.
        let consumed = limits.fuel.saturating_sub(store.get_fuel().unwrap_or(0));
        #[cfg(test)]
        LAST_RUN_FUEL.with(|c| c.set(consumed));
        (r, consumed)
    }

    /// Deploy a verb authored in a source LANGUAGE (ADR-0010 / ADR-0024). The
    /// source is stored as-is (content-addressed) and bound to the shared
    /// interpreter runtime registered for its media type — there is NO per-upload
    /// compilation. At invoke time the host frames the source ahead of the
    /// request input and runs it through that runner.
    #[cfg(test)]
    pub fn deploy_source(
        &self,
        route: &str,
        source: &[u8],
        opts: DeployOptions,
    ) -> std::result::Result<DeployInfo, DeployError> {
        self.deploy_source_bound(route, source, opts, None, EdgeKinds::Record)
    }

    /// [`Self::prepare_deploy`] for source a seed directory ships: validated under the fixed
    /// `SEED_SOURCE_VALIDATE_WALL_MS` backstop, not the operator's upload window, so a slow node cannot
    /// leave a seeded verb undeployed. The source is a file the operator mounted, never request content.
    pub fn prepare_source_trusted(
        &self,
        route: &str,
        source: &[u8],
        opts: &DeployOptions,
    ) -> std::result::Result<PreparedDeploy, DeployError> {
        self.prepare_source(route, source, opts, None, super::frame::SEED_SOURCE_VALIDATE_WALL_MS)
    }

    /// `deploy_source`, optionally bound to the runner a verb's own record already names
    /// (`bound`) instead of the tier's currently registered one. A policy-only rewrite of a
    /// running verb passes it, so the verb stays manageable on a tier that has been withdrawn;
    /// its source is still re-validated, against that runner.
    pub(super) fn deploy_source_bound(
        &self,
        route: &str,
        source: &[u8],
        opts: DeployOptions,
        bound: Option<ScriptRuntime>,
        edges: EdgeKinds,
    ) -> std::result::Result<DeployInfo, DeployError> {
        let prepared = self.prepare_source(route, source, &opts, bound, self.ctx.validate_wall_ms)?;
        self.commit_deploy_with(route, source, prepared, opts, edges, None)
    }

    fn prepare_source(
        &self,
        route: &str,
        source: &[u8],
        opts: &DeployOptions,
        bound: Option<ScriptRuntime>,
        validate_wall_ms: u64,
    ) -> std::result::Result<PreparedDeploy, DeployError> {
        let kind = opts.kind;
        let allowed_calls = &opts.allowed_calls;
        let source_media_type = opts.source_media_type.clone();
        validate_verb_name(route)?;
        validate_accessor_kind(route, kind)?;
        validate_function_call_edges(&self.ctx.registry, kind, allowed_calls)?;
        validate_call_patterns(kind, allowed_calls)?;
        validate_http_calls(&self.ctx.registry, opts.http.is_some(), allowed_calls)?;
        // D4 (ADR-0095) is DELIBERATELY not enforced as a DEPLOY-TIME refusal
        // here — see `validate_function_llm_purity`'s doc comment (scope
        // note, resolved in fix round 1): the shared runner's
        // imports are the world SUPERSET, not this verb's own, so applying
        // the same declared-import CHECK here would refuse every
        // function-kind script verb outright rather than only ones that
        // actually import it. No longer hypothetical: the rebuilt js-runner
        // (`examples/js-runner`) DOES import `llm` today. What IS
        // enforced here, instead of a deploy-time refusal, is the EFFECTIVE
        // grant itself (below): a `function` never receives
        // `granted_llm = true`, full stop, regardless of what the runner
        // declares. The genuine D4.1 producer for a source `function`/`view`
        // is `llm::Host::complete`'s runtime `forbidden-side-effect` check
        // (`llm_refusal`'s purity arm, ordered ahead of the grant check,
        // ADR-0095 D4) — load-bearing for that
        // verb class, and belt-and-braces for a wasm-component verb (already
        // refused at deploy by `validate_function_llm_purity`).
        let runtime = match bound {
            Some(r) => r,
            None => self
                .ctx
                .script_runtime(&source_media_type)
                .ok_or_else(|| DeployError::UnsupportedLanguage(source_media_type.clone()))?,
        };

        // Bound the source a runtime ever parses (sec-F1): far below the 10 MiB
        // wasm cap, since a single verb script is small.
        if source.len() > MAX_SOURCE_BYTES {
            return Err(DeployError::InvalidSource(format!(
                "source is {} bytes; the limit for {source_media_type} is {MAX_SOURCE_BYTES}",
                source.len()
            )));
        }

        note_validation_spend(0);
        // Compile-only syntax check at upload (ADR-0024): reject a source that
        // won't parse — with the engine's message — rather than accepting it and
        // failing only at first invoke. Runs under a TIGHT budget so a pathological
        // parser is bounded well below the run-time limits (sec-F1 / perf-F5).
        // Runtime errors still surface at invoke.
        let validate_limits = Limits { wall_clock_ms: validate_wall_ms, ..VALIDATE_LIMITS };
        let (validated, validate_fuel) =
            self.run_runtime(&runtime.sha256, frame(FRAME_VALIDATE, source, &[]), validate_limits);
        note_validation_spend(validate_fuel);
        match validated {
            Ok(_) => {}
            // The operator's window elapsed: not a verdict on the source (restact#491).
            Err(InvokeError::Timeout) => return Err(DeployError::ValidationTimeout),
            Err(e) => return Err(validation_failure(e)),
        }

        Ok(PreparedDeploy(Prepared::Source { runtime }))
    }

    fn commit_source(
        &self,
        route: &str,
        source: &[u8],
        runtime: ScriptRuntime,
        opts: DeployOptions,
        edges: EdgeKinds,
        inherited: Option<HeldGrants>,
    ) -> std::result::Result<DeployInfo, DeployError> {
        let DeployOptions {
            kind,
            limits,
            allowed_calls,
            source_media_type,
            policy,
            grant_compose,
            grant_data,
            grant_event,
            grant_llm,
            produces,
            description,
            requires,
            schemas,
            runs_as_owner,
            invoker_grant,
            paused,
            deployed_by,
            http,
            stamp: stamp_ctx,
        } = opts;
        // The server stamps the tokens the shape implies; a deployer cannot remove them (ADR-0161 D4).
        let requires = crate::http_verb::stamped(&requires, http.as_ref());
        validate_verb_name(route)?;
        validate_accessor_kind(route, kind)?;
        validate_function_call_edges(&self.ctx.registry, kind, &allowed_calls)?;
        validate_call_patterns(kind, &allowed_calls)?;
        validate_http_calls(&self.ctx.registry, http.is_some(), &allowed_calls)?;
        // The record keeps the declared grants; the effective ones are computed against the
        // RUNNER's imports (its world is the superset). A grant only ever withholds a declared
        // capability, and the host still enforces allowed_calls + ACLs per verb at runtime.
        let granted_compose = declares_compose(&runtime.imports) && grant_compose;
        let granted_data = declares_data(&runtime.imports) && grant_data;
        // Event publish (ADR-0039): granted iff the shared runner declares the
        // `event` import. The current prebuilt runners predate it, so source
        // verbs are not yet granted publish (host lifecycle auto-publish covers
        // the demo); a rebuilt runner that imports `event` enables it.
        let granted_event = effective_event_grant(kind, declares_event(&runtime.imports) && grant_event);
        // `llm` (ADR-0095): D4's purity rule is an effective-grant gate here, not a deploy-time
        // refusal (see `effective_llm_grant`). The connector check is NOT here: it applies where a
        // grant is declared (the upload handler, bootstrap seeding), so a policy or code re-save
        // carries the stored declaration through.
        let granted_llm = effective_llm_grant(kind, &runtime.imports, grant_llm);
        crate::http_verb::check_record(
            route,
            matches!(kind, VerbKind::Action),
            http.as_ref(),
            &requires,
            &policy.execute,
            &policy.owner,
            granted_llm && http.as_ref().is_some_and(|h| h.verify.is_some()),
        )
        .map_err(DeployError::InvalidInput)?;

        // Store the source (content-addressed) only once the record is accepted; the
        // executable is the shared runner, already in the blob store + pre-cache.
        let source_sha = sha256_hex(source);
        self.store.put_blob(&source_sha, source).map_err(|e| DeployError::store(&e))?;

        // The record previously stored at THIS exact route, if any — see the
        // comment on the equivalent read in `deploy` (ADR-0089): preserves prior
        // data-property declarations AND feeds `apply_history`'s effective-hash-
        // triple comparison below.
        // restact#279 fix round 3: ONE canonical store key -- lookup, write and
        // notify all use the registry's spelling, never the raw string a deployer sent.
        let store_route = crate::registry::canonical_route(route);
        // A failed read is a refusal, never "no record": a creating write would name this writer as the author of everything.
        let prior_rec: Option<DeploymentRecord> = match self.store.deployment(&store_route) {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(target: crate::telemetry::facade::TARGET_MGMT, "deploy: the verb's record could not be read: {e}");
                return Err(DeployError::Unavailable(
                    "the verb's record could not be read from the store; retry".into(),
                    Retry::Invited,
                ));
            }
        };
        // An override only creates: a record here means the checks that allowed it no longer hold.
        if inherited.is_some() && prior_rec.is_some() {
            return Err(DeployError::Busy(WRITE_RACE_DETAIL.to_string()));
        }
        refuse_restoring_removed(route, &stamp_ctx, prior_rec.as_ref())?;
        // The record holds a grant decision for each capability some deployment's code declared (ADR-0205).
        let held = prior_rec
            .as_ref()
            .map(held_grants)
            .or(inherited)
            .unwrap_or_default()
            .union(declared_caps(&runtime.imports));
        // `put_blob` writes once, so the record's own source uploaded again must replace damaged bytes.
        if !matches!(stamp_ctx.authored, crate::store::Authored::Nothing)
            && prior_rec.as_ref().is_some_and(|p| p.source_sha256.as_deref() == Some(source_sha.as_str()))
        {
            self.store.repair_code_blob(&source_sha, source).map_err(|e| DeployError::store(&e))?;
        }
        let prior_props: Vec<PropertyDefRecord> = prior_rec
            .as_ref()
            .map(|r| {
                // ADR-0111 F5: a legacy stored `$`- or `@`-named declaration stays inert across redeploys.
                r.data_properties
                    .iter()
                    .filter(|p| !crate::wasm_exec::props::is_reserved_property(&p.name))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        let mut calls: Vec<String> = allowed_calls.iter().cloned().collect();
        calls.sort();
        let invoker_via = invoker_via_of(&edges, prior_rec.as_ref());
        let (action_calls, call_owners) = self.edge_records(kind, &allowed_calls, edges);
        let mut recorded_actions: Vec<String> = action_calls.iter().cloned().collect();
        recorded_actions.sort();
        let mut rec = DeploymentRecord {
            route: store_route.clone(),
            kind,
            sha256: runtime.sha256.clone(),
            source_sha256: Some(source_sha.clone()),
            component: true,
            fuel: limits.fuel,
            memory_bytes: limits.memory_bytes,
            wall_clock_ms: limits.wall_clock_ms,
            allowed_calls: calls,
            action_calls: recorded_actions,
            call_owners: call_owners.clone(),
            source_media_type: source_media_type.clone(),
            created_at_unix: now_unix(),
            owner: policy.owner.clone(),
            read: render_subjects(&policy.read),
            execute: render_subjects(&policy.execute),
            write: render_subjects(&policy.write),
            granted_compose: grant_compose,
            granted_data: grant_data,
            granted_event: grant_event,
            granted_llm: grant_llm,
            grants_held: Some(held.names()),
            http: http.clone(),
            produces: produces.clone(),
            description: description.clone(),
            requires: requires.clone(),
            input_schema: schemas.input.as_deref().cloned(),
            output_schema: schemas.output.as_deref().cloned(),
            data_properties: prior_props.clone(),
            imports: runtime.imports.clone(),
            runs_as_owner,
            invoker_grant,
            invoker_via: invoker_via.clone(),
            paused,
            deployed_by: None,
            first_deployed_at_unix: None,
            code_deployed_at_unix: None,
            history: Vec::new(),
            delegation: Default::default(),
            code_written_by: None,
            code_full_authority: false,
            code_written_delegated: false,
            declarations_written_by: None,
            props_written_by: None,
        };
        // ADR-0109 D6 c / D9: the version's provenance is set BEFORE the history
        // push (so the entry it supersedes keeps ITS provenance), and the stamp
        // is decided AFTER it, once the final owner and kind are known.
        set_version_provenance(&mut rec, &stamp_ctx);
        let writer = deployed_by.clone();
        rec.apply_history(prior_rec.as_ref(), deployed_by);
        rec.apply_writers(prior_rec.as_ref(), stamp_ctx.authored, writer.as_deref(), stamp_ctx.via.is_some());
        if self.ctx.coordinator.spans_nodes() {
            drop_unstored_history(&*self.store, &mut rec);
        }
        apply_stamp(&mut rec, prior_rec.as_ref(), writer.as_deref(), &stamp_ctx);
        crate::http_verb::stamp_record(&mut rec);
        self.store.put_deployment(&rec).map_err(|e| DeployError::store(&e))?;

        let (object_path, verb) = split_route(route);
        let gone = self.ctx.registry.insert(
            object_path,
            verb,
            DeployedVerb {
                sha256: runtime.sha256.clone(),
                source_sha256: Some(source_sha.clone()),
                kind,
                limits,
                imports: runtime.imports.clone(),
                allowed_calls,
                action_calls,
                call_owners,
                policy,
                granted_compose,
                granted_data,
                granted_event,
                granted_llm,
                declared: DeclaredGrants {
                    compose: grant_compose,
                    data: grant_data,
                    event: grant_event,
                    llm: grant_llm,
                    held,
                    settled: true,
                },
                source_media_type: source_media_type.clone(),
                produces,
                description,
                requires,
                schemas,
                data_properties: prior_props.iter().map(|p| Arc::new(p.to_def())).collect(),
                runs_as_owner,
                invoker_grant,
                invoker_via,
                owner_authored: rec.owner_authored(),
                code_writer: rec.code_writer(),
                anonymous_code: rec.anonymous_code(),
                elevated: rec.delegation.stamp.clone(),
                paused,
                code_fault: None,
                native: None,
                http,
            },
        );
        self.ctx.drop_unreferenced(gone);
        // Tell peer nodes to reload this route (ADR-0050); no-op single-node.
        self.ctx.coordinator.notify_registry_change(&store_route);
        // The 201/ETag identifies the SOURCE the caller uploaded (the runner hash
        // is shared across all script verbs), so report the source hash.
        Ok(DeployInfo {
            sha256: source_sha,
            imports: runtime.imports,
            script_grants: Some(ScriptGrants {
                compose: granted_compose,
                object: granted_data,
                event: granted_event,
                llm: granted_llm,
            }),
        })
    }

    /// Withdraw the interpreter tier for `media_type` from NEW deploys and discovery. Verbs
    /// already deployed keep the runner component their record names.
    pub fn withdraw_script_runtime(&self, media_type: &str) {
        self.ctx.withdrawn_runtimes.lock_safe().insert(media_type.to_string());
        self.ctx.script_runners.lock_safe().remove(media_type);
        self.ctx.unpin_runners(media_type, None);
    }

    /// Register the shared interpreter runtime for a source media type
    /// (ADR-0024): validate it is an import-allow-listed component, store it
    /// (content-addressed), warm its pre-instantiation, and record it so
    /// `deploy_source` can bind script verbs to it. Returns the runner hash.
    pub fn register_script_runtime(
        &self,
        media_type: &str,
        wasm: &[u8],
    ) -> std::result::Result<String, RunnerRegisterError> {
        let sha256 = sha256_hex(wasm);
        // Pinned before any compile, so the bound never evicts what this call writes (ADR-0172 D5).
        self.ctx.pin_runner(&sha256);
        // Re-registration of a runner this executor already compiled (the post-`reset`
        // bootstrap, restact#381): the content hash fixes the bytes, so its import list and
        // warm pre-instantiation are still valid and the multi-second load is skipped.
        let warm = self.ctx.pre_cache.lock_safe().is_pinned(&sha256);
        let known = if warm { self.ctx.runner_imports.lock_safe().get(&sha256).cloned() } else { None };
        let imports = match known {
            Some(imports) => {
                check_imports(&imports).map_err(DeployError::DisallowedImport)?;
                self.store.put_blob(&sha256, wasm).map_err(|e| DeployError::store(&e))?;
                // Already pinned (a reset keeps pins): the pin gains this language.
                if let Some(pre) = self.ctx.cached(&sha256) {
                    self.ctx.pin_loaded(&sha256, pre, 0, media_type);
                }
                imports
            }
            None => {
                // A non-component upload fails in compile_code as InvalidComponent.
                let (component, imports, charge) = self.compile_runner_code(wasm)?;
                check_imports(&imports).map_err(DeployError::DisallowedImport)?;
                // Refuse a runner that does not link before anything is stored; then warm the
                // lazy pre-cache so the first script invocation doesn't compile.
                let pre = self.link_check(&component, &imports)?;
                self.store.put_blob(&sha256, wasm).map_err(|e| DeployError::store(&e))?;
                if let Some(pre) = pre {
                    self.ctx.pin_loaded(&sha256, pre, charge, media_type);
                }
                self.ctx.runner_imports.lock_safe().insert(sha256.clone(), imports.clone());
                imports
            }
        };
        // `put_blob` writes once, and no redeploy repairs the shared runner, so damaged bytes are replaced here.
        // The tier runs from the bytes in hand, so a check that fails is reported and does not withdraw it.
        if let Err(e) = self.store.repair_code_blob(&sha256, wasm) {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_WASM,
                "warning: could not check or replace the stored copy of the {media_type} runner {sha256}: {e}"
            );
        }
        // A language holds one runner: the one it held before stops being pinned and is dropped with a ghost.
        self.ctx.unpin_runners(media_type, Some(&sha256));
        self.ctx
            .script_runners
            .lock_safe()
            .insert(media_type.to_string(), ScriptRuntime { sha256: sha256.clone(), imports });
        // A start loads the verbs before the runners register, so verbs fenced over this runner are read again.
        // One pass reads the runner once, however many verbs run on it.
        let fenced_here = |route: &String| {
            let (object_path, verb) = split_route(route);
            self.ctx.registry.is_fenced_at(object_path, verb, &sha256)
        };
        if self.ctx.registry.uploaded_routes().iter().any(fenced_here) {
            self.reload_all();
        }
        Ok(sha256)
    }
}

/// Map a failed validate run to a deploy error (restact#1150). Validation never runs the script,
/// so only a `syntax-error`, or a `memory-limit` from a parse too deep for the runner's stack, describes
/// the source (422); any other runner code (`internal`, an unknown one) or a host-side fault is the
/// server's (500). A trap or limit hit while *parsing* still rejects the source, with the engine's detail.
fn validation_failure(e: InvokeError) -> DeployError {
    match e {
        InvokeError::Guest { code, message } if code == "syntax-error" => DeployError::InvalidSource(message),
        InvokeError::Guest { code, message } if code == "memory-limit" => {
            DeployError::InvalidSource(format!("source rejected during validation: {message}"))
        }
        InvokeError::Guest { code, message } => DeployError::Internal(format!("{code}: {message}")),
        InvokeError::Internal(m) => DeployError::Internal(m),
        // The instance pool was full: not a verdict on the source.
        InvokeError::Busy { detail, .. } => DeployError::Busy(detail),
        // Validation runs none of the script, and the uploader wrote it, so the engine's text may go back.
        InvokeError::VerbFailed(f) => {
            DeployError::InvalidSource(format!("source rejected during validation: {}: {}", f.code(), f.log_text()))
        }
        e => DeployError::InvalidSource(format!("source rejected during validation: {e}")),
    }
}

/// Drops history entries whose code is no longer stored: a rollback to one could not run, and a multi-node store
/// refuses a record that names an absent blob, so keeping the entry would stop the owner redeploying over a verb
/// whose code was lost (ADR-0016). The probe reads no bytes; one that errors keeps the entry.
fn drop_unstored_history(store: &dyn crate::store::Store, rec: &mut crate::store::DeploymentRecord) {
    use crate::store::BlobRead;
    let gone = |sha: &str| matches!(store.get_blob_bounded(sha, 0), Ok(BlobRead::Missing));
    let before = rec.history.len();
    rec.history.retain(|e| !gone(&e.sha256) && !e.source_sha256.as_deref().is_some_and(gone));
    let dropped = before - rec.history.len();
    if dropped > 0 {
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_WASM,
            "warning: dropped {dropped} history entr{} of '{}' whose code is no longer stored",
            if dropped == 1 { "y" } else { "ies" },
            crate::egress::escape_field(&rec.route)
        );
    }
}

#[cfg(test)]
mod runner_frame_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemStore;

    fn opts(kind: VerbKind, grant_llm: bool) -> DeployOptions {
        DeployOptions {
            http: None,
            kind,
            limits: Limits::default(),
            allowed_calls: HashSet::new(),
            source_media_type: "application/wasm".to_string(),
            policy: Policy::default_for("anonymous"),
            grant_compose: false,
            grant_data: false,
            grant_event: false,
            grant_llm,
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

    /// The operator sees one line naming the record and how many history entries went, and nothing else is logged.
    #[test]
    fn dropping_unstored_history_says_which_record_and_how_many() {
        use tracing_subscriber::layer::SubscriberExt as _;
        let store = MemStore::new();
        let kept = "aa".repeat(32);
        store.put_blob(&kept, b"bytes").unwrap();
        let entry = |sha: &str| serde_json::json!({ "sha256": sha, "kind": "action", "superseded_at_unix": 1 });
        let mut rec: crate::store::DeploymentRecord = serde_json::from_value(serde_json::json!({
            "route": "o/{id}:v", "kind": "action", "sha256": kept, "fuel": 1, "memory_bytes": 1, "wall_clock_ms": 1,
            "history": [entry(&kept), entry(&"bb".repeat(32)), entry(&"cc".repeat(32))],
        }))
        .unwrap();
        let layer = crate::telemetry::test_capture::CaptureLayer::new();
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer.clone()), || {
            drop_unstored_history(&store, &mut rec)
        });
        assert_eq!(rec.history.len(), 1, "only the entry whose code is stored stays");
        let lines: Vec<String> =
            layer.events().into_iter().map(|e| e.fields.get("message").cloned().unwrap_or_default()).collect();
        assert_eq!(lines, ["warning: dropped 2 history entries of 'o/{id}:v' whose code is no longer stored"]);
        let mut again = rec.clone();
        let quiet = crate::telemetry::test_capture::CaptureLayer::new();
        tracing::subscriber::with_default(tracing_subscriber::registry().with(quiet.clone()), || {
            drop_unstored_history(&store, &mut again)
        });
        assert!(quiet.events().is_empty(), "nothing dropped, nothing logged");
    }

    /// A minimal, single-import wasm COMPONENT built from WAT: valid enough for
    /// `compile_code`'s `Component::from_binary` + import introspection (no
    /// working export needed) — the same technique `http_tests.rs`'s
    /// `component_importing` helper uses at the HTTP layer, exercised here
    /// directly against the executor.
    fn component_importing(interface: &str) -> Vec<u8> {
        crate::tests::link_at_deploy_tests::verb_component(&format!(r#"(import "{interface}" (instance))"#))
    }

    /// A minimal, valid `EgressConfig` (ADR-0095 D8's own condition for
    /// `llm-connector`) — used by every test below that deploys a component
    /// importing `llm`, since the upload gate now refuses that import
    /// on a token-less host. Mirrors `discovery.rs`'s own test fixture
    /// (`decide_egress_boot` with the same arguments) rather than
    /// hand-building an `EgressConfig` literal, so both stay in sync with
    /// what a REAL boot-time config looks like.
    fn configured_egress() -> Arc<crate::egress::EgressConfig> {
        match crate::egress::decide_egress_boot(
            Some("api.example.com:443"),
            Some("ws/{ws}/connectors"),
            false,
            true,
            Default::default(),
        ) {
            crate::egress::EgressBoot::On { config, .. } => config,
            other => panic!("expected the feature to configure, got {other:?}"),
        }
    }

    #[test]
    fn validate_function_llm_purity_refuses_only_function_with_llm() {
        let with_llm = vec!["rest-act:plugin/llm@0.1.0".to_string()];
        let without_llm = vec!["rest-act:plugin/host@0.1.0".to_string()];

        assert!(validate_function_llm_purity(VerbKind::Action, &with_llm).is_ok());
        assert!(validate_function_llm_purity(VerbKind::Action, &without_llm).is_ok());
        assert!(validate_function_llm_purity(VerbKind::Function, &without_llm).is_ok());

        let err =
            validate_function_llm_purity(VerbKind::Function, &with_llm).expect_err("function + llm import must refuse");
        assert!(matches!(&err, DeployError::FunctionEffectfulImport(m) if m.contains("typed-connector")), "{err}");
    }

    #[test]
    fn declares_llm_true_from_a_real_compiled_components_import_list() {
        let store = Arc::new(MemStore::new());
        let exec = WasmtimeExecutor::new(store).expect("build executor");
        let wasm = component_importing("rest-act:plugin/llm@0.1.0");
        let (_component, imports, _) = exec.compile_code(&wasm).expect("compiles");
        assert!(
            declares_llm(&imports),
            "a REAL compiled component's own import list must be seen by declares_llm: {imports:?}"
        );

        let wasm_no_llm = component_importing("rest-act:plugin/event@0.1.0");
        let (_component, imports, _) = exec.compile_code(&wasm_no_llm).expect("compiles");
        assert!(!declares_llm(&imports), "{imports:?}");
    }

    #[test]
    fn deploy_refuses_a_function_component_that_imports_llm() {
        let store = Arc::new(MemStore::new());
        let mut exec = WasmtimeExecutor::new(store).expect("build executor");
        // D4 is a KIND-level refusal, distinct from D8's HOST-level one this
        // test isn't exercising — configure egress so a token-less host's D8
        // refusal can't mask what this test is actually pinning.
        exec.set_egress_config(configured_egress());
        let wasm = component_importing("rest-act:plugin/llm@0.1.0");

        // `DeployInfo` (the `Ok` payload) carries no `Debug` impl, so match
        // rather than `expect_err`/`unwrap_err` (both require `T: Debug`).
        match exec.deploy("d4:probe", &wasm, opts(VerbKind::Function, true)) {
            Err(DeployError::FunctionEffectfulImport(_)) => {}
            Err(other) => panic!("expected FunctionEffectfulImport, got {other:?}"),
            Ok(_) => panic!("a function importing llm must be refused at deploy"),
        }

        // The SAME component deployed as an action succeeds — the refusal is
        // about the DECLARED import + KIND, not the bytes.
        exec.deploy("d4:probe", &wasm, opts(VerbKind::Action, true)).expect("action importing llm must deploy");
    }

    #[test]
    fn granted_llm_is_persisted_and_re_derived_across_a_registry_restart() {
        // Grant persisted: deploy an action-kind verb that imports `llm` and
        // grants it, on a durable (shared) store.
        let store = Arc::new(MemStore::new());
        let mut exec1 = WasmtimeExecutor::new(store.clone()).expect("build executor 1");
        // D8: a component declaring `llm` only deploys on a host that
        // advertises `llm-connector` — unrelated to what THIS test pins
        // (persistence across a restart), so configure it out of the way.
        exec1.set_egress_config(configured_egress());
        let wasm = component_importing("rest-act:plugin/llm@0.1.0");
        exec1.deploy("restart:probe", &wasm, opts(VerbKind::Action, true)).expect("deploy with llm granted");
        let before = exec1.verb_info("restart:probe").expect("deployed");
        assert!(before.granted_llm, "freshly deployed grant must be true");

        // Re-derived: a SECOND executor over the SAME store simulates a process
        // restart (`WasmtimeExecutor::new` calls `load_from_store`, which
        // re-derives `granted_llm` from the stored declaration and the imports
        // exactly where `granted_event`/`granted_compose`/`granted_data` do —
        // `host/src/wasm_exec/lifecycle.rs`'s `index_record`).
        let exec2 = WasmtimeExecutor::new(store).expect("build executor 2");
        let after = exec2.verb_info("restart:probe").expect("reloaded from store");
        assert!(after.granted_llm, "the grant must survive a registry reload");
        assert_eq!(after.imports, before.imports);
    }

    // ---- D8's upload gate — "a component importing `llm` on a --
    // ---- host without the token is refused at upload" --------------------

    #[test]
    fn deploy_refuses_a_component_importing_llm_when_egress_is_unconfigured() {
        let store = Arc::new(MemStore::new());
        let exec = WasmtimeExecutor::new(store).expect("build executor");
        // No `set_egress_config` — the default, token-less shape.
        let wasm = component_importing("rest-act:plugin/llm@0.1.0");
        match exec.deploy("d8:probe", &wasm, opts(VerbKind::Action, true)) {
            Err(DeployError::DisallowedImport(bad)) => {
                assert!(bad.starts_with("rest-act:plugin/llm"), "the refused import must be named, got {bad:?}");
            }
            Err(other) => panic!("expected DisallowedImport, got {other:?}"),
            Ok(_) => panic!("a component importing llm must be refused at upload on a token-less host"),
        }
    }

    #[test]
    fn deploy_admits_a_component_importing_llm_once_egress_is_configured() {
        let store = Arc::new(MemStore::new());
        let mut exec = WasmtimeExecutor::new(store).expect("build executor");
        exec.set_egress_config(configured_egress());
        let wasm = component_importing("rest-act:plugin/llm@0.1.0");
        exec.deploy("d8:probe", &wasm, opts(VerbKind::Action, true))
            .expect("a component importing llm must deploy once the host advertises the token");
    }

    #[test]
    fn deploy_never_refuses_an_import_free_component_on_a_token_less_host() {
        // D8's gate is scoped to the `llm` import specifically — a
        // token-less host must still admit any OTHER component exactly as
        // before (the D8 predicate must never become an accidental blanket
        // refusal).
        let store = Arc::new(MemStore::new());
        let exec = WasmtimeExecutor::new(store).expect("build executor");
        let wasm = component_importing("rest-act:plugin/event@0.1.0");
        exec.deploy("d8:probe", &wasm, opts(VerbKind::Action, false))
            .expect("a component that never imports llm must deploy on a token-less host");
    }

    // ---- review fix round ------------------------------------------

    /// I-2's fix, exercised directly: a `DeploymentRecord` with `granted_llm`
    /// ABSENT (the pre-ADR-0095 shape — no legacy record ever had this field)
    /// must reload as NOT granted. `#[serde(default)]` (false), not
    /// `grant_true` — a spend-bearing capability is never granted by default,
    /// unlike `granted_event`/`granted_compose`/`granted_data`, which are
    /// neither credentialed nor spend-bearing.
    #[test]
    fn legacy_record_with_no_granted_llm_field_reloads_as_not_granted() {
        let json = serde_json::json!({
            "route": "legacy:probe",
            "kind": "action",
            "sha256": "deadbeef",
            "fuel": 1,
            "memory_bytes": 1,
            "wall_clock_ms": 1,
            "imports": ["rest-act:plugin/llm@0.1.0"],
            // `granted_llm` deliberately ABSENT — the exact shape a record
            // persisted before ADR-0095 existed has.
        });
        let rec: DeploymentRecord = serde_json::from_value(json).expect("a pre-ADR-0095 record must still deserialize");
        assert!(
            !rec.granted_llm,
            "an absent granted_llm must default to false, never true — a spend-bearing \
             capability is never granted by default"
        );
    }

    /// ADR-0102 T6 (persistence, half 1): a `DeploymentRecord` JSON without the
    /// `description` field — the exact shape every record persisted before this
    /// ADR has — still deserializes, and reloads as none (not an error, not
    /// `Some("")`).
    #[test]
    fn legacy_record_with_no_description_field_reloads_as_none() {
        let json = serde_json::json!({
            "route": "legacy:nodesc",
            "kind": "action",
            "sha256": "deadbeef",
            "fuel": 1,
            "memory_bytes": 1,
            "wall_clock_ms": 1,
            // `description` deliberately ABSENT.
        });
        let rec: DeploymentRecord = serde_json::from_value(json).expect("a pre-ADR-0102 record must still deserialize");
        assert_eq!(
            rec.description, None,
            "an absent description must reload as none, as a pre-grant record reloads as \
             not granted"
        );
        assert!(rec.input_schema.is_none() && rec.output_schema.is_none(), "absent schemas must reload as none");
    }

    /// ADR-0102 T6 (persistence, half 2): a description survives a durable
    /// restart. Two executors sharing ONE store stand in for a process
    /// restart against the same durable manifest (the SAME technique
    /// `reload_route_and_reload_all_converge_a_peer_change` uses for a cross-
    /// node reload) — `WasmtimeExecutor::new` calls `load_from_store` at
    /// construction, which is exactly the boot-time reload path.
    #[test]
    fn description_survives_a_reload_from_the_durable_store() {
        // A shared `MemStore` (either a cloned `Arc`, or one handle passed to
        // two executors) never actually leaves process memory, so it cannot
        // distinguish "the field round-tripped through a real durable write"
        // from "the field never left RAM" — it would stay green even if
        // `description` carried `#[serde(skip)]` in `store.rs`'s
        // `DeploymentRecord` (fix-forward S3). Use a REAL `FsStore` on a temp
        // directory, drop node A, and open a fresh `FsStore` on the SAME
        // directory for node B — a genuine simulated restart.
        let dir = tempfile::tempdir().expect("tempdir");
        let store_a: Arc<dyn VerbStore> =
            Arc::new(crate::store::FsStore::open(dir.path()).expect("open FsStore (node A)"));
        let node_a = WasmtimeExecutor::new(store_a).expect("node A");
        let mut o = opts(VerbKind::Action, false);
        o.description = Some("Counts the words.".to_string());
        node_a
            .deploy("persist:desc", &crate::tests::link_at_deploy_tests::verb_component(""), o)
            .expect("deploy with description");
        drop(node_a);

        let store_b: Arc<dyn VerbStore> =
            Arc::new(crate::store::FsStore::open(dir.path()).expect("reopen FsStore (node B)"));
        let node_b = WasmtimeExecutor::new(store_b).expect("node B (simulated restart)");
        let info = node_b.verb_info("persist:desc").expect("persist:desc reloaded on node B");
        assert_eq!(
            info.description.as_deref(),
            Some("Counts the words."),
            "a description must survive a durable reload"
        );
    }

    /// S4 (fix-forward) durable-restart coverage for the SOURCE/JS path's OWN
    /// record construction (`deploy_source`'s `DeploymentRecord`,
    /// `deploy.rs`'s line labeled ADR-0102 in that function) — the sibling
    /// gap `http_tests.rs`'s `description_lifecycle_over_the_js_source_path`
    /// cannot close on its own: that test drives ONE live process
    /// throughout, so it can observe `deploy_source`'s LIVE `DeployedVerb`
    /// construction but never its PERSISTED `DeploymentRecord` one — exactly
    /// the gap the wasm-path test above needed a real restart to catch on
    /// plain `deploy()`. Confirmed as a real gap (not a hypothetical one):
    /// mutating `deploy_source`'s `DeploymentRecord` construction to drop the
    /// description made `description_lifecycle_over_the_js_source_path`
    /// still PASS; this test is what closes that hole.
    ///
    /// Requires the built js-runner artifact (`examples/js-runner`, `make
    /// build-js-runner`); skips gracefully when absent UNLESS
    /// `RESTACT_REQUIRE_JS=1` (mirrors `http_tests.rs`'s
    /// `require_js_or_skip` idiom, duplicated here since that helper is
    /// private to that module).
    #[test]
    fn description_survives_a_reload_for_a_source_backed_verb_too() {
        let repo_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
        let runner_path = repo_root.join("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
        let runner_bytes = match std::fs::read(&runner_path) {
            Ok(b) => b,
            Err(_) => {
                if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
                    panic!("RESTACT_REQUIRE_JS=1 but js-runner unavailable at {}", runner_path.display());
                }
                eprintln!("  (skip) js-runner unavailable");
                return;
            }
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let store_a: Arc<dyn VerbStore> =
            Arc::new(crate::store::FsStore::open(dir.path()).expect("open FsStore (node A)"));
        let node_a = WasmtimeExecutor::new(store_a).expect("node A");
        node_a.register_script_runtime("text/javascript", &runner_bytes).expect("register js runtime");
        let mut o = opts(VerbKind::Action, false);
        o.source_media_type = "text/javascript".to_string();
        o.description = Some("Counts the words (source).".to_string());
        let src = br#"function invoke(i){ return "ok"; }"#;
        node_a.deploy_source("persist:jsdesc", src, o).expect("deploy_source with description");
        drop(node_a);

        // A source verb's runtime is re-affirmed from the persisted record
        // itself on reload (`lifecycle.rs`'s `index_record`) — node B needs
        // no explicit `register_script_runtime` call, exactly like a real
        // boot's `bootstrap_js_runner` call is independent of this.
        let store_b: Arc<dyn VerbStore> =
            Arc::new(crate::store::FsStore::open(dir.path()).expect("reopen FsStore (node B)"));
        let node_b = WasmtimeExecutor::new(store_b).expect("node B (simulated restart)");
        let info = node_b.verb_info("persist:jsdesc").expect("persist:jsdesc reloaded on node B");
        assert_eq!(
            info.description.as_deref(),
            Some("Counts the words (source)."),
            "a description must survive a durable reload for a SOURCE-backed verb too"
        );
    }

    /// restact#541: the validation ledger records the fuel a FAILING source validation consumed
    /// (the amount the management plane charges), notes a bare start for a refused component
    /// compile, and stays empty for a refusal decided before any validation work.
    #[test]
    fn the_validation_ledger_records_what_a_refused_deploy_spent() {
        let repo_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
        let runner_path = repo_root.join("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
        let Ok(runner_bytes) = std::fs::read(&runner_path) else {
            if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
                panic!("RESTACT_REQUIRE_JS=1 but js-runner unavailable at {}", runner_path.display());
            }
            eprintln!("  (skip) js-runner unavailable");
            return;
        };
        let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
        exec.register_script_runtime("text/javascript", &runner_bytes).expect("register js runtime");
        let mut o = opts(VerbKind::Action, false);
        o.source_media_type = "text/javascript".to_string();

        begin_validation_ledger();
        let r = exec.deploy_source("ledger:bad", b"function invoke(i){ return ; ((( }", o.clone());
        assert!(matches!(r, Err(DeployError::InvalidSource(_))), "{:?}", r.as_ref().err());
        let spent = take_validation_spend().expect("a source that failed validation ran it");
        assert!(spent > 0, "the ledger must carry the fuel the validation consumed, got {spent}");

        // A large source that fails to parse consumes more fuel than the flat deploy cost, and the
        // charge follows the fuel, not the floor.
        begin_validation_ledger();
        let mut big = String::from("function invoke(i){ return 1; }\n");
        while big.len() < 245_000 {
            big.push_str("var aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa = [1,2,3,4,5,6,7,8,9];\n");
        }
        big.push_str("(((\n");
        let r = exec.deploy_source("ledger:big", big.as_bytes(), o.clone());
        assert!(matches!(r, Err(DeployError::InvalidSource(_))), "{:?}", r.as_ref().err());
        let big_spent = take_validation_spend().expect("ran validation");
        assert!(big_spent > crate::DEPLOY_FUEL, "a large failing source must exceed the flat cost, got {big_spent}");
        assert_eq!(
            crate::management::validation_charge(big_spent),
            big_spent,
            "the debit is the consumed fuel when it exceeds the floor"
        );
        assert_eq!(
            crate::management::validation_charge(spent),
            crate::DEPLOY_FUEL,
            "a small source is charged the floor"
        );

        // Two preparations in one request (a hint that is re-prepared) pay for both. Each run's fuel differs by a few steps
        // with the instance's random seed, so the amounts are checked against the run that produced them: the ledger holds
        // each run's own consumption, and the second run's adds to the first's exactly.
        begin_validation_ledger();
        note_validation_spend(5);
        note_validation_spend(7);
        assert_eq!(take_validation_spend(), Some(12), "validations in one request add up");
        begin_validation_ledger();
        let _ = exec.deploy_source("ledger:bad", b"function invoke(i){ return ; ((( }", o.clone());
        let first = LAST_RUN_FUEL.with(|c| c.get());
        assert!(first > 0, "the first validation consumed fuel");
        assert_eq!(VALIDATION_SPEND.with(|c| c.get()), Some(first), "the ledger holds what the first run consumed");
        let _ = exec.deploy_source("ledger:bad", b"function invoke(i){ return ; ((( }", o.clone());
        let second = LAST_RUN_FUEL.with(|c| c.get());
        assert!(second > 0, "the second validation consumed fuel");
        assert_eq!(take_validation_spend(), Some(first + second), "validations in one request add up");

        begin_validation_ledger();
        let r = exec.deploy("ledger:junk", b"not a component", opts(VerbKind::Action, false));
        assert!(matches!(r, Err(DeployError::InvalidComponent(_))), "{:?}", r.as_ref().err());
        assert_eq!(take_validation_spend(), Some(0), "a refused compile is validation work with no fuel figure");

        begin_validation_ledger();
        let r = exec.deploy_source("ledger:ok", b"function invoke(i){ return 1; }", {
            let mut o2 = o.clone();
            o2.kind = VerbKind::Action;
            o2
        });
        assert!(r.is_ok(), "{:?}", r.as_ref().err());
        take_validation_spend();

        // A verb name the registry refuses is decided before any validation work.
        begin_validation_ledger();
        let r = exec.deploy_source("not a verb name", b"function invoke(i){}", o);
        assert!(r.is_err(), "{:?}", r.as_ref().err());
        assert_eq!(take_validation_spend(), None, "a refusal before validation ran is free");
    }

    /// A review's M-5 probe, pasted in verbatim as a permanent test:
    /// deploy action+llm, redeploy the SAME route as function+no-llm (so the
    /// route's CURRENT kind is function), then roll back to the llm-importing
    /// history entry — the rollback must still be refused, because
    /// `rollback` preserves the CURRENTLY REGISTERED kind (function) and
    /// re-runs the target bytes through `deploy`, which re-checks D4 against
    /// that kind.
    #[test]
    fn rollback_into_a_function_with_llm_history_is_refused() {
        let store = Arc::new(MemStore::new());
        let mut exec = WasmtimeExecutor::new(store).expect("build executor");
        // D8 is orthogonal to what this test pins (D4's kind-preserving
        // rollback refusal) — configure egress so the initial action+llm
        // deploy below (and the later rollback attempt, which re-runs the
        // SAME bytes through `deploy`) never trips the D8 gate instead.
        exec.set_egress_config(configured_egress());
        let llm_wasm = component_importing("rest-act:plugin/llm@0.1.0");
        let plain = crate::tests::link_at_deploy_tests::verb_component("");
        let sha_llm = exec
            .deploy("rb:probe", &llm_wasm, opts(VerbKind::Action, true))
            .map(|i| i.sha256)
            .expect("action+llm deploys");
        exec.deploy("rb:probe", &plain, opts(VerbKind::Function, true))
            .map(|_| ())
            .expect("function + no-llm redeploy admitted");
        match exec.rollback("rb:probe", &sha_llm, None, None, None, None, None) {
            Some(Err(DeployError::FunctionEffectfulImport(_))) => {}
            Some(Err(other)) => panic!("expected FunctionEffectfulImport, got {other:?}"),
            Some(Ok(_)) => panic!("rollback flipped a function into importing llm"),
            None => panic!("verb missing"),
        }
    }

    /// A coordinator ruling's gate item: a `function`-kind script
    /// verb is NEVER granted `llm`, even once a rebuilt runner declares the
    /// import — exercised directly against the pure `effective_llm_grant` gate
    /// (no wasm instantiation needed, so this holds regardless of whether
    /// a rebuilt runner declares it).
    #[test]
    fn deploy_source_never_grants_llm_to_a_function_even_if_the_runner_declares_it() {
        let imports_with_llm = vec!["rest-act:plugin/llm@0.1.0".to_string()];
        assert!(
            effective_llm_grant(VerbKind::Action, &imports_with_llm, true),
            "an action-kind script verb, granted, with a runner that declares llm, must be \
             granted"
        );
        assert!(
            !effective_llm_grant(VerbKind::Function, &imports_with_llm, true),
            "a function-kind script verb must NEVER be granted llm, even with grant_llm=true \
             and a runner that declares it"
        );
        assert!(
            !effective_llm_grant(VerbKind::Action, &imports_with_llm, false),
            "grant_llm=false must still withhold regardless of kind"
        );
        assert!(
            !effective_llm_grant(VerbKind::Function, &[], true),
            "no llm import at all must never grant, regardless of kind"
        );
    }

    /// A `syntax-error` or a parse-time `memory-limit` is the source's fault; any other runner code is a 500.
    #[test]
    fn validation_failure_blames_the_source_only_for_syntax_and_parse_overflow() {
        let g = |c: &str| InvokeError::Guest { code: c.into(), message: "m".into() };
        assert!(matches!(validation_failure(g("syntax-error")), DeployError::InvalidSource(_)));
        // A parse that overflows the stack is the source's fault, with the runner's detail after the fixed prefix.
        let overflow =
            InvokeError::Guest { code: "memory-limit".into(), message: "script stack limit exceeded".into() };
        match validation_failure(overflow) {
            DeployError::InvalidSource(m) => {
                assert_eq!(m, "source rejected during validation: script stack limit exceeded");
            }
            other => panic!("expected InvalidSource, got {other}"),
        }
        let full = InvokeError::Busy { detail: "full".into(), retry_after_secs: 1 };
        assert!(matches!(validation_failure(full), DeployError::Busy(_)));
        for c in ["internal", "never-heard-of-it", "cpu-budget"] {
            assert!(matches!(validation_failure(g(c)), DeployError::Internal(_)), "{c}");
        }
        assert!(matches!(validation_failure(InvokeError::Internal("x".into())), DeployError::Internal(_)));
        assert!(matches!(validation_failure(InvokeError::OutOfFuel), DeployError::InvalidSource(_)));
    }
}
