//! The `Executor` seam.
//!
//! REST/ACT keeps its protocol/HTTP layer independent of *where* a verb's
//! WebAssembly actually runs. An [`Executor`] deploys a verb's component and
//! invokes it; the reference in-process `WasmtimeExecutor` implements this in
//! Phase 1, and cloud adapters (Cloudflare Workers for Platforms, AWS Lambda,
//! GCP Cloud Run, Azure Hyperlight-Wasm) implement it in Phase 4.
//!
//! A verb's declared [`VerbLimits`] are normative regardless of backend; each
//! executor maps them onto its backend's native knobs at *deploy* time, not per
//! request. See `spec/concepts.md` §9.
#![allow(dead_code)] // scaffold: implementations land in Phase 1+

use std::future::Future;

/// A verb's REST/ACT route identifier, e.g. `"docs:wordCount"`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct VerbId(pub String);

/// Per-verb resource limits, declared at deploy time and advertised in
/// discovery. Mapped onto each backend's native limit knobs.
#[derive(Clone, Copy, Debug)]
pub struct VerbLimits {
    pub cpu_ms: u32,
    pub memory_mb: u32,
    pub wall_clock_s: u32,
    pub max_concurrency: u32,
}

/// A single request's resource budget, debited across the *entire* composition
/// call tree — not refreshed per hop. This is the primary denial-of-wallet
/// defense for chains (see `spec/concepts.md` §8, rule 3).
#[derive(Clone, Copy, Debug)]
pub struct Budget {
    /// Remaining CPU budget (Wasmtime fuel units).
    pub fuel_remaining: u64,
    /// Current composition depth (0 at the request entry point).
    pub depth: u32,
    /// Number of sub-invocations already started by the current verb.
    pub fan_out: u32,
}

/// Opaque request/response payloads (encoding negotiated at the HTTP layer).
pub type ComponentInput = Vec<u8>;
pub type ComponentOutput = Vec<u8>;

/// Why an invocation failed. Mapped to HTTP status + RFC 9457 Problem Details.
#[derive(Debug)]
pub enum ExecError {
    /// Wall-clock (epoch) deadline exceeded.
    Timeout,
    /// Linear-memory limit exceeded.
    OutOfMemory,
    /// Shared request budget exhausted (fuel/depth/fan-out).
    BudgetExhausted,
    /// Guest trapped (panic, unreachable, bad input handling).
    Trap(String),
    /// Verb not deployed.
    NotFound,
    /// Composition rule violation (undeclared edge, cycle, depth/fan-out).
    Composition(String),
}

/// Why a deploy failed.
#[derive(Debug)]
pub enum DeployError {
    /// Bytes are not a valid component / module.
    InvalidComponent(String),
    /// Imports a capability outside the allow-list (e.g. `wasi:sockets`).
    DisallowedImport(String),
    /// Exceeds the upload size cap.
    TooLarge,
}

/// A pluggable execution backend for ACT verbs.
///
/// Uses async-fn-in-trait; the host is generic over the concrete executor in
/// v1 (no `dyn` dispatch required yet).
pub trait Executor: Send + Sync {
    /// Validate, prepare, and register a verb's component bytes under `verb`.
    fn deploy(
        &self,
        verb: &VerbId,
        component: &[u8],
        limits: VerbLimits,
    ) -> impl Future<Output = Result<(), DeployError>> + Send;

    /// Invoke a deployed verb, debiting the shared request `budget`.
    fn invoke(
        &self,
        verb: &VerbId,
        input: ComponentInput,
        budget: &mut Budget,
    ) -> impl Future<Output = Result<ComponentOutput, ExecError>> + Send;
}
