//! Startup wiring: the script-tier runners and the startup seeding (ADR-0193).
//!
//! Registers the shared interpreter runtimes (JS via QuickJS, Python via monty) when their components are
//! present, then applies the `RESTACT_SEED_DIRS` plan. Nothing else is written at boot. A tier whose runner is
//! absent just starts off, unless the operator or the program requires it.

use crate::auth::Principal;
use crate::install_layout::{self, Pin, RunnerChoice, Tier};
use crate::store;
use crate::wasm_exec::CompileLimit;
use crate::AppState;

/// A script tier an embedder can require with [`crate::HostBuilder::require_script_tier`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptTier {
    /// `text/javascript` (`js` in `RESTACT_REQUIRE_SCRIPT_TIERS`).
    JavaScript,
    /// `text/x-python` (`python` in `RESTACT_REQUIRE_SCRIPT_TIERS`).
    Python,
}

pub(crate) const REQUIRE_SCRIPT_TIERS: &str = "RESTACT_REQUIRE_SCRIPT_TIERS";

/// Why a tier's runner did not register from a file.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TierGap {
    /// The operator turned the tier off.
    Off,
    /// The reason, for the operator to read.
    Failed(String),
}

/// The tiers this server must not start without, by who asked.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RequiredTiers {
    by_variable: Vec<Tier>,
    by_program: Vec<Tier>,
}

impl RequiredTiers {
    /// `raw` is the variable's value; unset or blank requires nothing. Any name but the two is refused, since a
    /// misspelled one would leave the tier unchecked.
    pub(crate) fn parse(raw: Option<&str>, program: &[ScriptTier]) -> Result<Self, String> {
        let by_variable = match raw {
            Some(v) if !v.trim().is_empty() => v
                .split(',')
                .map(|name| match name.trim() {
                    "js" => Some(Tier::Js),
                    "python" => Some(Tier::Py),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| {
                    format!(
                        "{REQUIRE_SCRIPT_TIERS}='{v}' is not a comma-separated list of js and python; refusing to start"
                    )
                })?,
            _ => Vec::new(),
        };
        let by_program = program
            .iter()
            .map(|t| match t {
                ScriptTier::JavaScript => Tier::Js,
                ScriptTier::Python => Tier::Py,
            })
            .collect();
        Ok(RequiredTiers { by_variable, by_program })
    }

    /// The refusal for a required `tier` with this `gap`. It names the variable when both ask, since that is what the
    /// operator can change.
    fn refusal(&self, tier: Tier, gap: &TierGap) -> Option<String> {
        let who = if self.by_variable.contains(&tier) {
            REQUIRE_SCRIPT_TIERS
        } else if self.by_program.contains(&tier) {
            "this program"
        } else {
            return None;
        };
        let name = match tier {
            Tier::Js => "js",
            Tier::Py => "python",
        };
        Some(match gap {
            TierGap::Off => {
                format!("{who} requires {name}, but {}=off turns that tier off; refusing to start", tier.wasm_var())
            }
            TierGap::Failed(reason) => format!(
                "{who} requires {name}, but the {} runner did not register: {reason}; refusing to start",
                tier.tier_name()
            ),
        })
    }
}

/// In a coupled object-binding mode (ADR-0030) the object owns its verbs, so a seeded verb needs a backing object
/// to exist, or the host would carry "ghost" verbs the mode forbids users from creating. Ensure the verb's deepest
/// concrete-ancestor object exists (empty, anonymous-owned, marked as seeded where authentication is configured)
/// before it is deployed. `implicit` mode creates and marks none, and only takes off a mark that an earlier boot with
/// authentication left.
/// Best-effort: a store hiccup just leaves the object unmaterialized.
pub(crate) fn ensure_backing_object(state: &AppState, route: &str) {
    let coupled = state.object_binding.is_coupled();
    if let Some(obj) = crate::registry::concrete_ancestor(route) {
        // A store fault is not "absent": skip the create (it could not tell whether the object
        // exists), leaving the verb to deploy without its backing object, as any other boot miss.
        // An object stored on an earlier boot is written again only when its mark no longer follows the server's
        // authentication, and one that somebody owns never.
        let due = match state.store.get_attrs(&obj) {
            Ok(a) => {
                let unowned = a.get("$owner").is_none_or(|o| o.as_str() == Some("anonymous"));
                match (a.contains_key(crate::policy::SEEDED_ATTR), state.auth_configured()) {
                    _ if a.is_empty() => coupled,
                    (true, false) => unowned,
                    (false, true) => unowned && coupled,
                    _ => false,
                }
            }
            Err(e) => {
                let obj = crate::egress::escape_field(&obj);
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_BOOT,
                    "warning: bootstrap could not check the backing object '{obj}': {e}"
                );
                false
            }
        };
        if due {
            // The ancestor-creation guard may refuse this create (a stored object another
            // principal owns sits below it). That degrades like any other bootstrap miss: a
            // boot warning, and the verb deploys without its backing object.
            if let Err(e) = state.exec.object_put_origin(
                &obj,
                &Principal::seeder(),
                std::collections::BTreeMap::new(),
                std::collections::BTreeSet::new(),
                None,
                crate::ancestry_guard::CreateOrigin::seed(state),
            ) {
                let obj = crate::egress::escape_field(&obj);
                let e = crate::egress::escape_for_audit(&e.to_string()).into_owned();
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_BOOT,
                    "warning: bootstrap could not write the backing object '{obj}': {e}"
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
/// file that is absent or cannot be registered the re-affirmed runner stays, as in a source build. `Ok` only when a
/// runner was registered from a file.
pub(crate) fn bootstrap_tier(state: &AppState, tier: Tier, choice: &RunnerChoice, pin: &Pin) -> Result<(), TierGap> {
    let (kind, tier_name, wasm_var, media) = (tier.kind(), tier.tier_name(), tier.wasm_var(), tier.media());
    // The line is derived from the real state: `off` only when the tier is no longer served, else
    // the stored runner a default boot left standing.
    let off = |reason: String| {
        if state.exec.script_languages().iter().any(|l| l == media) {
            println!("{}: stored runner kept ({})", tier.label(), reason);
        } else {
            println!("{}: off ({})", tier.label(), reason);
        }
    };
    let (file, explicit) = match choice {
        RunnerChoice::Off => {
            state.exec.withdraw_script_runtime(media);
            off(format!("{wasm_var}=off"));
            return Err(TierGap::Off);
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
                let reason = format!("cannot read {path}: {e}");
                off(reason.clone());
                return Err(TierGap::Failed(reason));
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
            let reason = format!("no runner at {path}");
            off(reason.clone());
            return Err(TierGap::Failed(reason));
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
        off(format!("sha256 does not match the pin from {source}"));
        return Err(TierGap::Failed(format!("sha256 of {path} is {actual} but {source} pins {expected}")));
    }
    match state.exec.register_script_runtime(media, &bytes) {
        Ok(_) if pin.is_set() => {
            println!("{}: {} sha256 {}… (pin: {})", tier.label(), path, &actual[..12], source);
            Ok(())
        }
        Ok(_) => {
            println!("{}: {} sha256 {}…", tier.label(), path, &actual[..12]);
            Ok(())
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
            let reason = match (e.limit, &e.error) {
                // The operator can lift either limit, so the line names the limit and the variable that sets it.
                (Some(CompileLimit::Cpu { seconds }), _) => {
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_BOOT,
                        "warning: the {kind} runner at {path} hit the compile CPU limit of {seconds} s (RESTACT_COMPILE_CPU_SECONDS); {tier_state}, raise the limit and restart to register it"
                    );
                    format!("{path} hit the compile CPU limit of {seconds} s (RESTACT_COMPILE_CPU_SECONDS)")
                }
                (Some(CompileLimit::WallClock { seconds }), _) => {
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_BOOT,
                        "warning: the {kind} runner at {path} was stopped at the compile wall-clock limit of {seconds} s, which RESTACT_COMPILE_CPU_SECONDS sets; {tier_state}, raise the variable and restart to register it"
                    );
                    format!("{path} was stopped at the compile wall-clock limit of {seconds} s, which RESTACT_COMPILE_CPU_SECONDS sets")
                }
                (None, e) => {
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_BOOT,
                        "warning: could not register {kind} runtime from {path}: {e}"
                    );
                    format!("{path}: {e}")
                }
            };
            off(format!("could not register {path}"));
            Err(TierGap::Failed(reason))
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
    let _ = bootstrap_tier(state, Tier::Js, &RunnerChoice::Explicit(path.into()), &tier_pin(Tier::Js));
}

/// Test helper: the Python twin of [`bootstrap_js_runner`].
#[cfg(test)]
pub(crate) fn bootstrap_py_runner(state: &AppState, path: &str) {
    let _ = bootstrap_tier(state, Tier::Py, &RunnerChoice::Explicit(path.into()), &tier_pin(Tier::Py));
}

/// The startup sequence, env-configured: register the script-tier runners, then apply the `RESTACT_SEED_DIRS` plan
/// (ADR-0193). The seed directories are read and checked before anything is written, so a refused plan leaves the store
/// as it was. The operator clean-reset (`POST /admin/reset`, ADR-0047) runs [`bootstrap_with`] on a plan it made before
/// the wipe, so a reseed is the sequence a restart runs.
///
/// Only the boot checks `required`, once both runners were tried and before any seed is written. A reset leaves a
/// server that is already serving, so there a runner that fails stays a warning.
pub(crate) fn bootstrap_all(state: &AppState, required: &RequiredTiers) -> Result<(), String> {
    let plan = crate::seed::plan_from_env(state).map_err(|e| e.to_string())?;
    for (tier, outcome) in start_runners(state) {
        if let Some(refusal) = outcome.err().and_then(|gap| required.refusal(tier, &gap)) {
            return Err(refusal);
        }
    }
    apply_seeds(state, plan).map_err(|e| e.to_string())
}

/// The reset's bootstrap, on a plan already made and without the check on required tiers. The runners always register
/// first, so a seed entry that fails leaves the host with its tiers, as a restart that refused boot would not have but
/// a reset must.
pub(crate) fn bootstrap_with(
    state: &AppState,
    turn: CompileTurn,
    plan: Option<crate::seed::SeedPlan>,
) -> Result<(), crate::seed::SeedError> {
    // A reseed compiles under the lease the reset already holds, at the parallel thread count, and every
    // compile site in the sequence rides on it: none asks the scheduler (ADR-0164 D3, D4).
    let _reseed = match turn {
        CompileTurn::Unqueued => None,
        CompileTurn::Reseed(lease) => Some(Reseed::begin(lease)),
    };
    // This server is already serving, so a runner that failed was warned about and does not end it.
    let _ = start_runners(state);
    apply_seeds(state, plan)
}

/// Try both runners and say how each went.
fn start_runners(state: &AppState) -> [(Tier, Result<(), TierGap>); 2] {
    // Taken first so a hook the seeding writes fire sees the set, and again once the runners
    // have registered, since they change `source-languages`.
    crate::discovery::refresh_advertised_features(state);
    let paths = BootPaths::from_env();
    let outcomes = [(Tier::Js, &paths.js_runner), (Tier::Py, &paths.py_runner)]
        .map(|(t, choice)| (t, bootstrap_tier(state, t, choice, &tier_pin(t))));
    crate::discovery::refresh_advertised_features(state);
    outcomes
}

fn apply_seeds(state: &AppState, plan: Option<crate::seed::SeedPlan>) -> Result<(), crate::seed::SeedError> {
    match plan {
        Some(plan) => crate::seed::apply(state, &plan),
        None => Ok(()),
    }
}

/// Whose turn the bootstrap's compiles take. A reseed holds the reset's lease for its whole length; without a
/// scheduler there is no lease, and they run unqueued, as a boot's always do.
pub(crate) enum CompileTurn {
    Unqueued,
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
