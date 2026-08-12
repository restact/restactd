//! The deploy pipeline and source-language runtime registration.
//!
//! Deploying a verb from a wasm component (`deploy`) or from interpreted source
//! bound to a shared runner (`deploy_source`, ADR-0024) — validate, enforce the
//! import allow-list, content-address, persist, and index — plus registering a
//! shared interpreter runtime and the compile-only source validation it runs.

use super::*;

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
    // Lifecycle hooks (ADR-0035) are side-effecting → must be actions, so the
    // host can invoke `onCreate`/`onChange`/`onDelete` as the action they are.
    if is_lifecycle_hook(verb) && kind != VerbKind::Action {
        return Err(DeployError::InvalidAccessor(format!(
            "lifecycle hook '{verb}' must be an action (got {})",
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
    let mut chars = verb.chars();
    let ok = matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_alphanumeric());
    if !ok {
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
/// runtime; the full per-edge-kind call-graph model is M11.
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

/// Validate any `*:<verbName>` compose patterns in the declared call list
/// (ADR-0043). A token starting with `*` must be exactly the supported
/// whole-path wildcard form, and a `function` may not declare one at all —
/// a dynamic edge can't be statically checked by `validate_function_call_edges`,
/// so the purity contradiction (C2) is rejected up front rather than left to
/// the runtime function→action refusal alone.
fn validate_call_patterns(
    kind: VerbKind,
    allowed_calls: &HashSet<String>,
) -> std::result::Result<(), DeployError> {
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

impl WasmtimeExecutor {
    /// Deploy a verb from its component `wasm` bytes under route id `route`
    /// (e.g. `docs/{id}:wordCount`): validate (compile), enforce the import
    /// allow-list, persist (content-addressed blob + record), and index it.
    pub fn deploy(
        &self,
        route: &str,
        wasm: &[u8],
        opts: DeployOptions,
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
            produces,
            runs_as_owner,
            invoker_grant,
            deployed_by,
        } = opts;
        validate_verb_name(route)?;
        validate_accessor_kind(route, kind)?;
        validate_function_call_edges(&self.ctx.registry, kind, &allowed_calls)?;
        validate_call_patterns(kind, &allowed_calls)?;
        // Validate + introspect the component.
        let (component, imports) = self.compile_code(wasm)?;
        // Deny-by-default import allow-list.
        if let Err(bad) = check_imports(&imports) {
            return Err(DeployError::DisallowedImport(bad));
        }
        let sha256 = sha256_hex(wasm);
        // A grant can only WITHHOLD a declared capability, never add one.
        let granted_compose = declares_compose(&imports) && grant_compose;
        let granted_data = declares_data(&imports) && grant_data;
        // Event publish (ADR-0039): granted iff declared AND not denied at deploy
        // (`?event=deny`), symmetric with compose/object.
        let granted_event = declares_event(&imports) && grant_event;

        // The record previously stored at THIS exact route, if any (ADR-0089's
        // extension of the pre-existing `prior_props` hook — the one cross-deploy
        // state carry that already existed): preserves any data-property
        // declarations set out-of-band through `set_properties`, AND is the
        // input `apply_history` below compares this deploy's effective hash
        // triple against to decide whether to push a history entry.
        let prior_rec: Option<DeploymentRecord> = self.store.deployment(route).ok().flatten();
        let prior_props: Vec<PropertyDefRecord> =
            prior_rec.as_ref().map(|r| r.data_properties.clone()).unwrap_or_default();

        // Persist: content-addressed blob + deployment record.
        let mut calls: Vec<String> = allowed_calls.iter().cloned().collect();
        calls.sort();
        let mut rec = DeploymentRecord {
            route: route.to_string(),
            kind: kind.as_str().to_string(),
            sha256: sha256.clone(),
            fuel: limits.fuel,
            memory_bytes: limits.memory_bytes,
            wall_clock_ms: limits.wall_clock_ms,
            allowed_calls: calls,
            source_media_type: source_media_type.to_string(),
            created_at_unix: now_unix(),
            owner: policy.owner.clone(),
            read: render_subjects(&policy.read),
            execute: render_subjects(&policy.execute),
            write: render_subjects(&policy.write),
            granted_compose,
            granted_data,
            granted_event,
            produces: produces.clone(),
            data_properties: prior_props.clone(),
            imports: imports.clone(),
            source_sha256: None,
            runs_as_owner,
            invoker_grant,
            deployed_by: None,
            first_deployed_at_unix: None,
            code_deployed_at_unix: None,
            history: Vec::new(),
        };
        rec.apply_history(prior_rec.as_ref(), deployed_by);
        self.store.put_blob(&sha256, wasm).map_err(|e| DeployError::Io(e.to_string()))?;
        self.store.put_deployment(&rec).map_err(|e| DeployError::Io(e.to_string()))?;

        // We compiled `component` to validate; warm the lazy pre-cache with it so
        // the first invocation after deploy doesn't recompile (PERF-C2).
        if let Ok(ip) = self.ctx.linker.instantiate_pre(&component) {
            if let Ok(pre) = PluginObjectComposeEventPre::new(ip) {
                self.ctx.pre_cache.lock_safe().insert(sha256.clone(), Arc::new(pre));
            }
        }

        // Index in memory.
        let (object_path, verb) = split_route(route);
        self.ctx.registry.insert(
            object_path,
            verb,
            DeployedVerb {
                sha256: sha256.clone(),
                kind,
                limits,
                imports: imports.clone(),
                allowed_calls,
                policy,
                granted_compose,
                granted_data,
                granted_event,
                source_media_type: source_media_type.to_string(),
                source_sha256: None,
                produces,
                data_properties: prior_props.iter().map(|p| p.to_def()).collect(),
                runs_as_owner,
                invoker_grant,
                native: None,
            },
        );
        // Tell peer nodes to reload this route (ADR-0050 cross-node control plane).
        // No-op on the single-node coordinator.
        self.ctx.coordinator.notify_registry_change(route);
        Ok(DeployInfo { sha256, imports })
    }

    /// Deploy a verb authored in a source LANGUAGE (ADR-0010 / ADR-0024). The
    /// source is stored as-is (content-addressed) and bound to the shared
    /// interpreter runtime registered for its media type — there is NO per-upload
    /// compilation. At invoke time the host frames the source ahead of the
    /// request input and runs it through that runner.
    /// Run the shared runner component (by content hash) with a framed payload
    /// under default limits, no object data and no granted capabilities — used to
    /// compile-only-validate a source upload (ADR-0024). Validate mode never runs
    /// the script, so the denied caps are belt-and-suspenders; the fuel/epoch/
    /// memory limits bound a pathological parser.
    fn run_runtime(
        &self,
        runner_sha: &str,
        payload: Vec<u8>,
        limits: Limits,
    ) -> std::result::Result<Vec<u8>, InvokeError> {
        let pre = self.ctx.pre_for_sha(runner_sha)?;
        let deadline = (limits.wall_clock_ms / self.ctx.tick_ms).max(1);
        let state = HostState {
            wasi: WasiCtxBuilder::new().build(),
            table: ResourceTable::new(),
            max_memory: limits.memory_bytes,
            oom: false,
            ctx: self.ctx.clone(),
            pool: Arc::new(AtomicU64::new(limits.fuel)),
            call_stack: Arc::new(Mutex::new(Vec::new())),
            allowed_calls: HashSet::new(),
            verb: "<validate>".to_string(),
            // Validation never runs the script and grants no capabilities, so the
            // side-effect gates are unreachable; the most restrictive kind anyway.
            kind: VerbKind::Function,
            principal: Principal::anonymous(),
            invoker: Principal::anonymous(),
            invoker_granted: false,
            effective: CapSet { compose: false, data: false, event: false },
            fan_out: 0,
            data: None,
            request: None,
        };
        instantiate_and_call(&self.ctx.engine, &pre, state, deadline, limits.fuel, payload).0
    }

    pub fn deploy_source(
        &self,
        route: &str,
        source: &[u8],
        opts: DeployOptions,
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
            produces,
            runs_as_owner,
            invoker_grant,
            deployed_by,
        } = opts;
        validate_verb_name(route)?;
        validate_accessor_kind(route, kind)?;
        validate_function_call_edges(&self.ctx.registry, kind, &allowed_calls)?;
        validate_call_patterns(kind, &allowed_calls)?;
        let runtime = self
            .ctx
            .script_runtime(&source_media_type)
            .ok_or_else(|| DeployError::UnsupportedLanguage(source_media_type.clone()))?;

        // Bound the source a runtime ever parses (sec-F1): far below the 10 MiB
        // wasm cap, since a single verb script is small.
        if source.len() > MAX_SOURCE_BYTES {
            return Err(DeployError::InvalidSource(format!(
                "source is {} bytes; the limit for {source_media_type} is {MAX_SOURCE_BYTES}",
                source.len()
            )));
        }

        // Compile-only syntax check at upload (ADR-0024): reject a source that
        // won't parse — with the engine's message — rather than accepting it and
        // failing only at first invoke. Runs under a TIGHT budget so a pathological
        // parser is bounded well below the run-time limits (sec-F1 / perf-F5).
        // Runtime errors still surface at invoke.
        match self.run_runtime(&runtime.sha256, frame(FRAME_VALIDATE, source, &[]), VALIDATE_LIMITS) {
            Ok(_) => {}
            Err(InvokeError::Guest { message, .. }) => return Err(DeployError::InvalidSource(message)),
            // A trap / limit hit while *parsing* means the source is rejected, not
            // a clean syntax diagnostic — still 422, with the engine's detail.
            Err(e) => return Err(DeployError::InvalidSource(format!("source rejected during validation: {e}"))),
        }

        // Store the source (content-addressed); the executable is the shared
        // runner, already in the blob store + pre-cache.
        let source_sha = sha256_hex(source);
        self.store.put_blob(&source_sha, source).map_err(|e| DeployError::Io(e.to_string()))?;

        // Grants are computed against the RUNNER's imports (its world is the
        // superset); a grant only ever withholds a declared capability, and the
        // host still enforces allowed_calls + ACLs per verb at runtime.
        let granted_compose = declares_compose(&runtime.imports) && grant_compose;
        let granted_data = declares_data(&runtime.imports) && grant_data;
        // Event publish (ADR-0039): granted iff the shared runner declares the
        // `event` import. The current prebuilt runners predate it, so source
        // verbs are not yet granted publish (host lifecycle auto-publish covers
        // the demo); a rebuilt runner that imports `event` enables it.
        let granted_event = declares_event(&runtime.imports) && grant_event;

        // The record previously stored at THIS exact route, if any — see the
        // comment on the equivalent read in `deploy` (ADR-0089): preserves prior
        // data-property declarations AND feeds `apply_history`'s effective-hash-
        // triple comparison below.
        let prior_rec: Option<DeploymentRecord> = self.store.deployment(route).ok().flatten();
        let prior_props: Vec<PropertyDefRecord> =
            prior_rec.as_ref().map(|r| r.data_properties.clone()).unwrap_or_default();

        let mut calls: Vec<String> = allowed_calls.iter().cloned().collect();
        calls.sort();
        let mut rec = DeploymentRecord {
            route: route.to_string(),
            kind: kind.as_str().to_string(),
            sha256: runtime.sha256.clone(),
            source_sha256: Some(source_sha.clone()),
            fuel: limits.fuel,
            memory_bytes: limits.memory_bytes,
            wall_clock_ms: limits.wall_clock_ms,
            allowed_calls: calls,
            source_media_type: source_media_type.clone(),
            created_at_unix: now_unix(),
            owner: policy.owner.clone(),
            read: render_subjects(&policy.read),
            execute: render_subjects(&policy.execute),
            write: render_subjects(&policy.write),
            granted_compose,
            granted_data,
            granted_event,
            produces: produces.clone(),
            data_properties: prior_props.clone(),
            imports: runtime.imports.clone(),
            runs_as_owner,
            invoker_grant,
            deployed_by: None,
            first_deployed_at_unix: None,
            code_deployed_at_unix: None,
            history: Vec::new(),
        };
        rec.apply_history(prior_rec.as_ref(), deployed_by);
        self.store.put_deployment(&rec).map_err(|e| DeployError::Io(e.to_string()))?;

        let (object_path, verb) = split_route(route);
        self.ctx.registry.insert(
            object_path,
            verb,
            DeployedVerb {
                sha256: runtime.sha256.clone(),
                source_sha256: Some(source_sha.clone()),
                kind,
                limits,
                imports: runtime.imports.clone(),
                allowed_calls,
                policy,
                granted_compose,
                granted_data,
                granted_event,
                source_media_type: source_media_type.clone(),
                produces,
                data_properties: prior_props.iter().map(|p| p.to_def()).collect(),
                runs_as_owner,
                invoker_grant,
                native: None,
            },
        );
        // Tell peer nodes to reload this route (ADR-0050); no-op single-node.
        self.ctx.coordinator.notify_registry_change(route);
        // The 201/ETag identifies the SOURCE the caller uploaded (the runner hash
        // is shared across all script verbs), so report the source hash.
        Ok(DeployInfo { sha256: source_sha, imports: runtime.imports })
    }

    /// Register the shared interpreter runtime for a source media type
    /// (ADR-0024): validate it is an import-allow-listed component, store it
    /// (content-addressed), warm its pre-instantiation, and record it so
    /// `deploy_source` can bind script verbs to it. Returns the runner hash.
    pub fn register_script_runtime(
        &self,
        media_type: &str,
        wasm: &[u8],
    ) -> std::result::Result<String, DeployError> {
        // A non-component upload fails in compile_code as InvalidComponent.
        let (component, imports) = self.compile_code(wasm)?;
        check_imports(&imports).map_err(DeployError::DisallowedImport)?;
        let sha256 = sha256_hex(wasm);
        self.store.put_blob(&sha256, wasm).map_err(|e| DeployError::Io(e.to_string()))?;
        // Warm the lazy pre-cache so the first script invocation doesn't compile.
        if let Ok(ip) = self.ctx.linker.instantiate_pre(&component) {
            if let Ok(pre) = PluginObjectComposeEventPre::new(ip) {
                self.ctx.pre_cache.lock_safe().insert(sha256.clone(), Arc::new(pre));
            }
        }
        self.ctx
            .script_runners
            .lock_safe()
            .insert(media_type.to_string(), ScriptRuntime { sha256: sha256.clone(), imports });
        Ok(sha256)
    }
}
