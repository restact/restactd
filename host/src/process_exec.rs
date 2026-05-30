//! Process-isolation `Executor` backend (ADR-0019).
//!
//! Runs each invocation in a fresh worker SUBPROCESS — a separate OS address
//! space — that opens the same durable store, loads the verbs, and runs the
//! whole composition tree locally. The parent keeps the management/state plane
//! (deploy, the registry, quotas) in-process and delegates only execution to
//! the worker, so a sandbox escape or a Spectre side channel in a verb cannot
//! reach the host or another request's worker. Requires a durable data dir
//! (`RESTACT_DATA_DIR`), since the worker reaches the verbs through the store.

use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde::{Deserialize, Serialize};

use crate::auth::Principal;
use crate::executors::Executor;
use crate::policy::Policy;
use crate::registry::VerbInfo;
use crate::wasm_exec::{DeployError, DeployInfo, InvokeError, Limits, VerbKind, WasmtimeExecutor};

/// The request a parent sends a worker over stdin (small: the worker reaches the
/// verb components through the shared store, not over IPC).
#[derive(Serialize, Deserialize)]
pub struct WireRequest {
    pub root: String,
    pub input_b64: String,
    pub principal: Option<String>,
    pub required: Option<String>,
    // Full principal, so per-property ACL matchers (role:/scope:/claim:) behave
    // identically under process isolation (ADR-0020).
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub claims: std::collections::BTreeMap<String, String>,
}

/// The worker's reply over stdout: the output, or a pre-mapped error.
#[derive(Serialize, Deserialize)]
pub struct WireResponse {
    pub ok: bool,
    pub output_b64: Option<String>,
    pub status: Option<u16>,
    pub code: Option<String>,
    pub detail: Option<String>,
}

pub fn b64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}
pub fn unb64(s: &str) -> Vec<u8> {
    STANDARD.decode(s).unwrap_or_default()
}

pub struct ProcessExecutor {
    inner: WasmtimeExecutor,
    data_dir: String,
    exe: PathBuf,
}

impl ProcessExecutor {
    pub fn new(inner: WasmtimeExecutor, data_dir: String) -> std::io::Result<Self> {
        Ok(Self { inner, data_dir, exe: std::env::current_exe()? })
    }

    fn run_in_worker(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
    ) -> Result<Vec<u8>, InvokeError> {
        let req = WireRequest {
            root: route.to_string(),
            input_b64: b64(&input),
            principal: principal.subject.clone(),
            required: required.map(|k| k.as_str().to_string()),
            scopes: principal.scopes.clone(),
            roles: principal.roles.clone(),
            claims: principal.claims.clone(),
        };
        let req_json = serde_json::to_vec(&req).map_err(|e| host_err(e.to_string()))?;
        let mut child = Command::new(&self.exe)
            .env("RESTACT_WORKER", "1")
            .env("RESTACT_DATA_DIR", &self.data_dir)
            .env_remove("RESTACT_ISOLATION")
            .env_remove("RESTACT_QUOTA_FUEL")
            .env_remove("RESTACT_QUOTA_CALLS")
            .env_remove("RESTACT_JWT_SECRET")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| host_err(format!("spawn worker: {e}")))?;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&req_json)
            .map_err(|e| host_err(format!("write worker stdin: {e}")))?;
        let out = child.wait_with_output().map_err(|e| host_err(format!("worker wait: {e}")))?;
        let resp: WireResponse = serde_json::from_slice(&out.stdout).map_err(|e| {
            host_err(format!("decode worker response: {e}; stderr was inherited"))
        })?;
        if resp.ok {
            Ok(unb64(&resp.output_b64.unwrap_or_default()))
        } else {
            Err(InvokeError::Remote {
                status: resp.status.unwrap_or(500),
                code: resp.code.unwrap_or_else(|| "host-error".to_string()),
                detail: resp.detail.unwrap_or_default(),
            })
        }
    }
}

fn host_err(detail: String) -> InvokeError {
    InvokeError::Remote { status: 500, code: "host-error".to_string(), detail }
}

impl Executor for ProcessExecutor {
    // State + management plane stay in the parent process.
    #[allow(clippy::too_many_arguments)]
    fn deploy(
        &self,
        route: &str,
        wasm: &[u8],
        kind: VerbKind,
        limits: Limits,
        allowed_calls: HashSet<String>,
        source_media_type: &str,
        policy: Policy,
        grant_compose: bool,
    ) -> Result<DeployInfo, DeployError> {
        self.inner
            .deploy(route, wasm, kind, limits, allowed_calls, source_media_type, policy, grant_compose)
    }
    fn descriptors(&self) -> Vec<VerbInfo> {
        self.inner.descriptors()
    }
    fn resolve_kind(&self, route: &str) -> Option<VerbKind> {
        self.inner.resolve_kind(route)
    }
    fn verb_policy(&self, route: &str) -> Option<Policy> {
        self.inner.verb_policy(route)
    }
    fn verb_code(&self, route: &str) -> Option<(Vec<u8>, String)> {
        self.inner.verb_code(route)
    }
    fn verb_info(&self, route: &str) -> Option<VerbInfo> {
        self.inner.verb_info(route)
    }
    fn replace_code(&self, route: &str, wasm: &[u8]) -> Option<Result<DeployInfo, DeployError>> {
        self.inner.replace_code(route, wasm)
    }
    fn set_policy(&self, route: &str, policy: Policy) -> Option<Result<(), DeployError>> {
        self.inner.set_policy(route, policy)
    }
    fn verb_props(&self, route: &str) -> Option<Vec<crate::store::PropertyDefRecord>> {
        self.inner.verb_props(route)
    }
    fn set_properties(
        &self,
        route: &str,
        props: Vec<crate::store::PropertyDefRecord>,
    ) -> Option<Result<(), DeployError>> {
        self.inner.set_properties(route, props)
    }
    fn remove(&self, route: &str) -> bool {
        self.inner.remove(route)
    }

    // Execution is delegated to an isolated worker process.
    fn invoke(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
    ) -> Result<Vec<u8>, InvokeError> {
        let label = principal.label().to_string();
        // Quota stays parent-side. Count-based here; fuel attribution under
        // process isolation (worker reporting consumed fuel) is a refinement.
        if self.inner.quota_exceeded(&label) {
            return Err(InvokeError::Quota);
        }
        let result = self.run_in_worker(route, required, principal, input);
        self.inner.quota_debit(&label, 0);
        result
    }
}
