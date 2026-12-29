//! Startup wiring: the script-tier runners and the startup seeding (ADR-0193).
//!
//! Registers the shared interpreter runtimes (JS via QuickJS, Python via monty) when their components are
//! present, then applies the `RESTACT_SEED_DIRS` plan. Nothing else is written at boot. A tier whose runner is
//! absent just starts off.

use crate::auth::Principal;
use crate::install_layout::{self, Pin, RunnerChoice, Tier};
use crate::store;
use crate::wasm_exec::CompileLimit;
use crate::AppState;

/// In a coupled object-binding mode (ADR-0030) the object owns its verbs, so a seeded verb needs a backing object
/// to exist, or the host would carry "ghost" verbs the mode forbids users from creating. Ensure the verb's deepest
/// concrete-ancestor object exists (empty, anonymous-owned) before it is deployed. A no-op in `implicit` mode.
/// Best-effort: a store hiccup just leaves the object unmaterialized.
pub(crate) fn ensure_backing_object(state: &AppState, route: &str) {
    if !state.object_binding.is_coupled() {
        return;
    }
    if let Some(obj) = crate::registry::concrete_ancestor(route) {
        // `object_owner` is `Some` iff the object exists — an O(1) state read, not
        // an O(N) index scan (PERF-2).
        // A store fault is not "absent": skip the create (it could not tell whether the object
        // exists), leaving the verb to deploy without its backing object, as any other boot miss.
        let absent = match state.exec.object_owner(&obj) {
            Ok(o) => o.is_none(),
            Err(e) => {
                let obj = crate::egress::escape_field(&obj);
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_BOOT,
                    "warning: bootstrap could not check the backing object '{obj}': {e}"
                );
                false
            }
        };
        if absent {
            // The ancestor-creation guard may refuse this create (a stored object another
            // principal owns sits below it). That degrades like any other bootstrap miss: a
            // boot warning, and the verb deploys without its backing object.
            if let Err(e) = state.exec.object_put_origin(
                &obj,
                &Principal::anonymous(),
                std::collections::BTreeMap::new(),
                std::collections::BTreeSet::new(),
                None,
                crate::ancestry_guard::CreateOrigin::Seed,
            ) {
                let obj = crate::egress::escape_field(&obj);
                let e = crate::egress::escape_for_audit(&e.to_string()).into_owned();
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_BOOT,
                    "warning: bootstrap could not create the backing object '{obj}': {e}"
                );
            }
        }
    }
}

/// The runner files the startup registration reads, each from the environment variable the server reads.
pub(crate) struct BootPaths {
    pub(crate) js_runner: RunnerChoice,
    pub(crate) py_runner: RunnerChoice,
}

impl BootPaths {
    pub(crate) fn from_env() -> Self {
        let layout = install_layout::layout();
        let env = |k: &str| std::env::var(k).ok();
        BootPaths {
            js_runner: install_layout::runner_choice(Tier::Js, env("RESTACT_JS_RUNNER_WASM").as_deref(), layout),
            py_runner: install_layout::runner_choice(Tier::Py, env("RESTACT_PY_RUNNER_WASM").as_deref(), layout),
        }
    }
}

/// Register one script tier's runner under the lookup rule and pin (design release.md 5.1-5.3):
/// the runner (ADR-0024, ADR-0025) is the untrusted-code TCB, so `choice` names the file, `pin`
/// gates its sha256, and a runner that is not registered from a file at this boot is withdrawn
/// when the tier is `Off`, when the operator named an unreadable file, or when any pin is in force
/// (a runner re-affirmed from a stored verb must not stand in for it). With no pin and a default
/// file that is absent or cannot be registered the re-affirmed runner stays, as in a source build. Returns whether
/// a runner was registered from a file.
pub(crate) fn bootstrap_tier(state: &AppState, tier: Tier, choice: &RunnerChoice, pin: &Pin) -> bool {
    let (kind, tier_name, wasm_var, media) = (tier.kind(), tier.tier_name(), tier.wasm_var(), tier.media());
    // The line is derived from the real state: `off` only when the tier is no longer served, else
    // the stored runner a default boot left standing.
    let off = |reason: String| {
        if state.exec.script_languages().iter().any(|l| l == media) {
            println!("{}: stored runner kept ({})", tier.label(), reason);
        } else {
            println!("{}: off ({})", tier.label(), reason);
        }
        false
    };
    let (file, explicit) = match choice {
        RunnerChoice::Off => {
            state.exec.withdraw_script_runtime(media);
            return off(format!("{wasm_var}=off"));
        }
        RunnerChoice::Explicit(f) => (f, true),
        RunnerChoice::Default(f) => (f, false),
    };
    // Canonical when the file exists, as given otherwise.
    let path = std::fs::canonicalize(file).unwrap_or_else(|_| file.clone()).display().to_string();
    let source = pin.source(tier);
    let bytes = match std::fs::read(file) {
        Ok(b) => b,
        Err(e) => {
            if explicit {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_BOOT,
                    "warning: {kind} runner file {path} named by {wasm_var} cannot be read: {e}; {tier_name} tier off"
                );
                state.exec.withdraw_script_runtime(media);
                return off(format!("cannot read {path}: {e}"));
            }
            // A pinned tier whose runner file is absent is withdrawn too: a pin means "only
            // this runner", and a runner re-registered from a stored verb is not it.
            if pin.is_set() {
                let pin_note = match pin {
                    Pin::Env(_) => format!("{source} is set"),
                    _ => format!("{source} pins a runner"),
                };
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_BOOT,
                    "warning: {kind} runner file {path} not found but {pin_note}; {tier_name} tier withdrawn"
                );
                state.exec.withdraw_script_runtime(media);
            }
            return off(format!("no runner at {path}"));
        }
    };
    // Integrity gate (review 4B-F3 / security-S1): the file's sha256 MUST match the pin before we
    // register it, so a swapped/rebuilt artifact cannot silently become the interpreter. On mismatch
    // we refuse and leave the tier OFF rather than run unverified bytes. With no pin we register
    // whatever is at the path; the printed sha is what an operator pins.
    let actual = store::sha256_hex(&bytes);
    if !pin.matches(&actual) {
        let expected = pin.expected();
        let hint = match pin {
            Pin::Release(_) => format!("; to run a different runner set both {wasm_var} and {}", tier.sha_var()),
            _ => String::new(),
        };
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_BOOT,
            "warning: {kind} runner at {path} sha256 is {actual} but {source} pins {expected}; refusing to register ({tier_name} tier disabled){hint}"
        );
        state.exec.withdraw_script_runtime(media);
        return off(format!("sha256 does not match the pin from {source}"));
    }
    match state.exec.register_script_runtime(media, &bytes) {
        Ok(_) if pin.is_set() => {
            println!("{}: {} sha256 {}… (pin: {})", tier.label(), path, &actual[..12], source);
            true
        }
        Ok(_) => {
            println!("{}: {} sha256 {}…", tier.label(), path, &actual[..12]);
            true
        }
        Err(e) => {
            // Pinned or named explicitly and not registered from the file: the tier is withdrawn,
            // so a runner reloaded from the store does not stand in for it.
            if pin.is_set() || explicit {
                state.exec.withdraw_script_runtime(media);
            }
            // A default boot with no pin leaves a stored runner serving, so the line says what is true.
            let tier_state = if state.exec.script_languages().iter().any(|l| l == media) {
                format!("the stored {tier_name} runner stays in use")
            } else {
                format!("{tier_name} tier off")
            };
            match (e.limit, &e.error) {
                // The operator can lift either limit, so the line names the limit and the variable that sets it.
                (Some(CompileLimit::Cpu { seconds }), _) => tracing::warn!(
                    target: crate::telemetry::facade::TARGET_BOOT,
                    "warning: the {kind} runner at {path} hit the compile CPU limit of {seconds} s (RESTACT_COMPILE_CPU_SECONDS); {tier_state}, raise the limit and restart to register it"
                ),
                (Some(CompileLimit::WallClock { seconds }), _) => tracing::warn!(
                    target: crate::telemetry::facade::TARGET_BOOT,
                    "warning: the {kind} runner at {path} was stopped at the compile wall-clock limit of {seconds} s, which RESTACT_COMPILE_CPU_SECONDS sets; {tier_state}, raise the variable and restart to register it"
                ),
                (None, e) => tracing::warn!(
                    target: crate::telemetry::facade::TARGET_BOOT,
                    "warning: could not register {kind} runtime from {path}: {e}"
                ),
            }
            off(format!("could not register {path}"))
        }
    }
}

/// The pin in force for `tier`: its `RESTACT_{JS,PY}_RUNNER_SHA`, else the baked release pin.
fn tier_pin(tier: Tier) -> Pin {
    install_layout::effective_pin(std::env::var(tier.sha_var()).ok().as_deref(), install_layout::baked_runner_sha(tier))
}

/// Test helper: register a runner file the way the boot does, with the environment's pin.
#[cfg(test)]
pub(crate) fn bootstrap_js_runner(state: &AppState, path: &str) {
    bootstrap_tier(state, Tier::Js, &RunnerChoice::Explicit(path.into()), &tier_pin(Tier::Js));
}

/// Test helper: the Python twin of [`bootstrap_js_runner`].
#[cfg(test)]
pub(crate) fn bootstrap_py_runner(state: &AppState, path: &str) {
    bootstrap_tier(state, Tier::Py, &RunnerChoice::Explicit(path.into()), &tier_pin(Tier::Py));
}

/// The startup sequence, env-configured: register the script-tier runners, then apply the `RESTACT_SEED_DIRS` plan
/// (ADR-0193). The seed directories are read and checked before anything is written, so a refused plan leaves the store
/// as it was. The operator clean-reset (`POST /admin/reset`, ADR-0047) runs [`bootstrap_with`] on a plan it made before
/// the wipe, so a reseed is the sequence a restart runs.
pub(crate) fn bootstrap_all(state: &AppState, turn: CompileTurn) -> Result<(), crate::seed::SeedError> {
    let plan = crate::seed::plan_from_env(state)?;
    bootstrap_with(state, turn, plan)
}

/// [`bootstrap_all`] with the plan already made. The runners always register first, so a seed entry that fails leaves
/// the host with its tiers, as a restart that refused boot would not have but a reset must.
pub(crate) fn bootstrap_with(
    state: &AppState,
    turn: CompileTurn,
    plan: Option<crate::seed::SeedPlan>,
) -> Result<(), crate::seed::SeedError> {
    // A reseed compiles under the lease the reset already holds, at the parallel thread count, and every
    // compile site in the sequence rides on it: none asks the scheduler (ADR-0164 D3, D4).
    let _reseed = match turn {
        CompileTurn::Boot => None,
        CompileTurn::Reseed(lease) => Some(Reseed::begin(lease)),
    };
    // Taken first so a hook the seeding writes fire sees the set, and again once the runners
    // have registered, since they change `source-languages`.
    crate::discovery::refresh_advertised_features(state);
    bootstrap_runners(state);
    crate::discovery::refresh_advertised_features(state);
    match plan {
        Some(plan) => crate::seed::apply(state, &plan),
        None => Ok(()),
    }
}

/// Whose turn the bootstrap's compiles take. At boot nothing is serving yet, so they run unqueued; a reseed
/// holds the reset's lease for its whole length.
pub(crate) enum CompileTurn {
    Boot,
    Reseed(crate::compile_cache::sched::Lease),
}

/// The reseed's hold on the compile slot: the lease, the debug mark that fails a compile site asking the
/// scheduler for its own turn, and the parallel thread count for this thread's compiles only.
struct Reseed {
    _threads: crate::compile_child::ReseedThreads,
    _mark: crate::compile_cache::sched::ReseedLeaseMark,
    _lease: crate::compile_cache::sched::Lease,
}

impl Reseed {
    fn begin(lease: crate::compile_cache::sched::Lease) -> Self {
        Reseed {
            _threads: crate::compile_child::ReseedThreads::set(),
            _mark: crate::compile_cache::sched::ReseedLeaseMark::set(),
            _lease: lease,
        }
    }
}

fn bootstrap_runners(state: &AppState) {
    let paths = BootPaths::from_env();
    let tier = |t: Tier, choice: &RunnerChoice| bootstrap_tier(state, t, choice, &tier_pin(t));
    tier(Tier::Js, &paths.js_runner);
    tier(Tier::Py, &paths.py_runner);
}
