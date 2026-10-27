//! Startup bootstrap wiring (best-effort, idempotent).
//!
//! Deploys the demo component, registers the shared interpreter runtimes (JS via
//! QuickJS / Python via monty) when their components are present, pre-deploys the
//! playground example verbs, and dogfoods the object-data capability by seeding
//! the project's own `docs/*.md` and deploying the markdown renderer. Every step
//! degrades gracefully when an artifact is absent — a fresh checkout that skipped
//! the example builds just starts with fewer verbs.

use std::collections::HashSet;

use crate::auth::Principal;
use crate::policy::Policy;
use crate::store;
use crate::wasm_exec::{DeployOptions, Limits, VerbKind};
use crate::AppState;

/// Source-language media types for the interpreted scripting tiers (ADR-0010).
/// The executable representation is always `application/wasm`; these name the
/// non-wasm *source* languages a shared interpreter runtime is registered for:
/// JavaScript via the QuickJS runner (ADR-0024) and Python via the monty runner
/// (ADR-0025).
const MEDIA_JS: &str = "text/javascript";
const MEDIA_PY: &str = "text/x-python";

/// In a coupled object-binding mode (ADR-0030) the object owns its verbs, so a
/// bootstrapped verb needs a backing object to exist — otherwise the demo server
/// would carry "ghost" verbs the mode itself forbids users from creating. Ensure
/// the verb's deepest concrete-ancestor object exists (empty, anonymous-owned)
/// before deploying it, so `docs:renderHTML`, `demo:*`, `counters/{id}:…` and the
/// rest are all backed by a real, listable object. A no-op in `implicit` mode
/// (preserving today's behavior). Best-effort: a store hiccup just leaves the
/// object unmaterialized. Bootstrap deploys go straight through the executor (not
/// the HTTP gate), so this is the only place the demo honors the mode.
pub(crate) fn ensure_backing_object(state: &AppState, route: &str) {
    if !state.object_binding.is_coupled() {
        return;
    }
    if let Some(obj) = crate::registry::concrete_ancestor(route) {
        // `object_owner` is `Some` iff the object exists — an O(1) state read, not
        // an O(N) index scan (PERF-2).
        if state.exec.object_owner(&obj).is_none() {
            // The ancestor-creation guard may refuse this create (a stored object another
            // principal owns sits below it). That degrades like any other bootstrap miss: a
            // boot warning, and the verb deploys without its backing object.
            if let Err(e) = state.exec.object_put(
                &obj,
                &Principal::anonymous(),
                std::collections::BTreeMap::new(),
                None,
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

pub(crate) fn bootstrap_demo(state: &AppState, path: &str) -> anyhow::Result<()> {
    let bytes = std::fs::read(path)?;
    // Deploy is idempotent (content-addressed + write-through), so re-running
    // bootstrap over a durable store just refreshes the same records. The demo
    // verbs are anonymous-owned with the default public-execute policy.
    ensure_backing_object(state, "demo:run");
    state.exec.deploy(
        "demo:run",
        &bytes,
        DeployOptions {
            kind: VerbKind::Action,
            limits: Limits::default(),
            allowed_calls: HashSet::from(["demo:other".to_string()]),
            source_media_type: "application/wasm".to_string(),
            policy: Policy::default_for("anonymous"),
            grant_compose: true,
            grant_data: true,
            grant_event: true,
            grant_llm: true,
            produces: None,
            description: None,
            runs_as_owner: false,
            invoker_grant: false,
            paused: false,
            deployed_by: None,
            stamp: Default::default(),
        },
    )?;
    ensure_backing_object(state, "demo:other");
    state.exec.deploy(
        "demo:other",
        &bytes,
        DeployOptions {
            kind: VerbKind::Action,
            limits: Limits::default(),
            allowed_calls: HashSet::new(),
            source_media_type: "application/wasm".to_string(),
            policy: Policy::default_for("anonymous"),
            grant_compose: true,
            grant_data: true,
            grant_event: true,
            grant_llm: true,
            produces: None,
            description: None,
            runs_as_owner: false,
            invoker_grant: false,
            paused: false,
            deployed_by: None,
            stamp: Default::default(),
        },
    )?;
    println!("bootstrapped verbs: demo:run -> {{demo:other}}, demo:other");
    Ok(())
}

/// Is a runner pin (`RESTACT_{JS,PY}_RUNNER_SHA`) set to a non-empty value?
fn runner_pin_set(var: &str) -> bool {
    std::env::var(var).is_ok_and(|v| !v.trim().is_empty())
}

/// Register the shared embedded-QuickJS JavaScript runtime (ADR-0024) if its
/// component is present (built by `scripts/build-js-runner.sh`). Absent is fine:
/// the host then starts without the JavaScript tier (PUT `text/javascript` →
/// 415; discovery omits the language).
pub(crate) fn bootstrap_js_runner(state: &AppState, path: &str) {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(_) => {
            // A pinned tier whose runner file is absent is withdrawn too: a pin means "only
            // this runner", and a runner re-registered from a stored verb is not it.
            if runner_pin_set("RESTACT_JS_RUNNER_SHA") {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_BOOT,
                    "warning: JS runner file {path} not found but RESTACT_JS_RUNNER_SHA is set; JavaScript tier withdrawn"
                );
                state.exec.withdraw_script_runtime(MEDIA_JS);
            }
            return;
        }
    };
    // Integrity gate (review 4B-F3 / security-S1): this runner is the untrusted-JS
    // TCB. If RESTACT_JS_RUNNER_SHA is set it is a pin — the file's sha256 MUST
    // match before we register it, so a swapped/rebuilt artifact (the WASI-SDK
    // build is not yet bit-reproducible) cannot silently become the interpreter.
    // On mismatch we refuse and leave the JS tier OFF rather than run unverified
    // bytes. Unset → register whatever is at `path` (dev default); the printed
    // sha is what an operator pins.
    let actual = store::sha256_hex(&bytes);
    if let Ok(expected) = std::env::var("RESTACT_JS_RUNNER_SHA") {
        let expected = expected.trim();
        if !expected.is_empty() && !expected.eq_ignore_ascii_case(&actual) {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_BOOT,
                "warning: JS runner at {path} sha256 is {actual} but RESTACT_JS_RUNNER_SHA pins {expected}; refusing to register (JavaScript tier disabled)"
            );
            state.exec.withdraw_script_runtime(MEDIA_JS);
            return;
        }
    }
    match state.exec.register_script_runtime(MEDIA_JS, &bytes) {
        Ok(sha) => println!("registered JavaScript runtime: {}…", &sha[..12.min(sha.len())]),
        Err(e) => {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_BOOT,
                "warning: could not register JS runtime from {path}: {e}"
            );
            // Pinned and not registered from the file: the tier is withdrawn, so a runner
            // reloaded from the store does not stand in for it.
            if runner_pin_set("RESTACT_JS_RUNNER_SHA") {
                state.exec.withdraw_script_runtime(MEDIA_JS);
            }
        }
    }
}

/// Register the shared embedded-monty Python runtime (ADR-0025) if its component
/// is present (built by `scripts/build-py-runner.sh`). Absent is fine: the host
/// then starts without the Python tier (PUT `text/x-python` → 415; discovery
/// omits the language). Mirrors `bootstrap_js_runner` — same TCB integrity gate.
pub(crate) fn bootstrap_py_runner(state: &AppState, path: &str) {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(_) => {
            // A pinned tier whose runner file is absent is withdrawn too: a pin means "only
            // this runner", and a runner re-registered from a stored verb is not it.
            if runner_pin_set("RESTACT_PY_RUNNER_SHA") {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_BOOT,
                    "warning: Python runner file {path} not found but RESTACT_PY_RUNNER_SHA is set; Python tier withdrawn"
                );
                state.exec.withdraw_script_runtime(MEDIA_PY);
            }
            return;
        }
    };
    // Integrity gate (security-S1): this runner is the untrusted-Python TCB. If
    // RESTACT_PY_RUNNER_SHA is set it is a pin — the file's sha256 MUST match
    // before we register it, so a swapped/rebuilt artifact cannot silently become
    // the interpreter. On mismatch we refuse and leave the Python tier OFF.
    let actual = store::sha256_hex(&bytes);
    if let Ok(expected) = std::env::var("RESTACT_PY_RUNNER_SHA") {
        let expected = expected.trim();
        if !expected.is_empty() && !expected.eq_ignore_ascii_case(&actual) {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_BOOT,
                "warning: Python runner at {path} sha256 is {actual} but RESTACT_PY_RUNNER_SHA pins {expected}; refusing to register (Python tier disabled)"
            );
            state.exec.withdraw_script_runtime(MEDIA_PY);
            return;
        }
    }
    match state.exec.register_script_runtime(MEDIA_PY, &bytes) {
        Ok(sha) => println!("registered Python runtime: {}…", &sha[..12.min(sha.len())]),
        Err(e) => {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_BOOT,
                "warning: could not register Python runtime from {path}: {e}"
            );
            // Pinned and not registered from the file: the tier is withdrawn, so a runner
            // reloaded from the store does not stand in for it.
            if runner_pin_set("RESTACT_PY_RUNNER_SHA") {
                state.exec.withdraw_script_runtime(MEDIA_PY);
            }
        }
    }
}

/// Pre-deploy the JavaScript example verbs (`hello:greet`, the counter on
/// `counters/{id}`) from `dir` — the same `site/examples/*.js` the playground
/// offers — so discovery and the demos page are non-empty on first load. Skipped
/// per-example if the file is absent or the JS runtime isn't registered.
pub(crate) fn bootstrap_js_examples(state: &AppState, dir: &str) {
    let examples: &[(&str, &str, VerbKind)] = &[
        ("hello.js", "hello:greet", VerbKind::Function),
        ("whoami.js", "whoami:me", VerbKind::Function),
        ("counter.js", "counters/{id}:increment", VerbKind::Action),
    ];
    let mut done = Vec::new();
    for (file, route, kind) in examples {
        let path = format!("{dir}/{file}");
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(_) => continue,
        };
        ensure_backing_object(state, route);
        match state.exec.deploy_source(
            route,
            &bytes,
            DeployOptions {
                kind: *kind,
                limits: Limits::default(),
                allowed_calls: HashSet::new(),
                source_media_type: MEDIA_JS.to_string(),
                policy: Policy::default_for("anonymous"),
                grant_compose: false,
                grant_data: true,
                grant_event: true,
                grant_llm: true,
                produces: None,
                description: None,
                runs_as_owner: false,
                invoker_grant: false,
                // Bootstrap-time deploys are host-owned, not caller-attributable
                // (ADR-0089): `deployed_by` stays absent, same as an anonymous
                // deploy.
                paused: false,
                deployed_by: None,
                stamp: Default::default(),
            },
        ) {
            Ok(_) => done.push(*route),
            Err(e) => tracing::warn!(
                target: crate::telemetry::facade::TARGET_GUEST_BOOT,
                "warning: could not bootstrap JS example '{route}': {e}"
            ),
        }
    }
    if !done.is_empty() {
        println!("bootstrapped JavaScript examples: {}", done.join(", "));
    }
}

/// Pre-deploy the Python example verbs (`hello-py:greet`, the counter on
/// `counters-py/{id}`) from `dir` — the same `site/examples/*.py` the playground
/// offers — so discovery is non-empty for the Python tier too. Distinct routes
/// from the JS examples so both tiers coexist in discovery. Skipped per-example
/// if the file is absent or the Python runtime isn't registered.
pub(crate) fn bootstrap_py_examples(state: &AppState, dir: &str) {
    let examples: &[(&str, &str, VerbKind)] = &[
        ("hello.py", "hello-py:greet", VerbKind::Function),
        ("whoami.py", "whoami-py:me", VerbKind::Function),
        ("counter.py", "counters-py/{id}:increment", VerbKind::Action),
    ];
    let mut done = Vec::new();
    for (file, route, kind) in examples {
        let path = format!("{dir}/{file}");
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(_) => continue,
        };
        ensure_backing_object(state, route);
        match state.exec.deploy_source(
            route,
            &bytes,
            DeployOptions {
                kind: *kind,
                limits: Limits::default(),
                allowed_calls: HashSet::new(),
                source_media_type: MEDIA_PY.to_string(),
                policy: Policy::default_for("anonymous"),
                grant_compose: false,
                grant_data: true,
                grant_event: true,
                grant_llm: true,
                produces: None,
                description: None,
                runs_as_owner: false,
                invoker_grant: false,
                // Bootstrap-time deploys are host-owned, not caller-attributable
                // (ADR-0089): `deployed_by` stays absent, same as an anonymous
                // deploy.
                paused: false,
                deployed_by: None,
                stamp: Default::default(),
            },
        ) {
            Ok(_) => done.push(*route),
            Err(e) => tracing::warn!(
                target: crate::telemetry::facade::TARGET_GUEST_BOOT,
                "warning: could not bootstrap Python example '{route}': {e}"
            ),
        }
    }
    if !done.is_empty() {
        println!("bootstrapped Python examples: {}", done.join(", "));
    }
}

/// Derive a page title from a markdown document's first H1, else the file stem.
fn doc_title(md: &str, stem: &str) -> String {
    for line in md.lines() {
        if let Some(h) = line.trim().strip_prefix("# ") {
            return format!("{} — REST:ACT", h.trim());
        }
    }
    format!("{stem} — REST:ACT")
}

/// Dogfood the object-data capability (ADR-0023): load the project's own
/// `docs/*.md` as object data under `docs/<name>` and deploy the markdown
/// renderer on `docs`. Then `GET /v1/docs/<name>` returns the stored markdown as
/// JSON and `GET /v1/docs/<name>:renderHTML` returns it rendered to HTML by a
/// sandboxed REST:ACT verb (resolved on `docs` via the inheritance walk).
/// Skipped gracefully if the renderer wasm or the docs dir is absent (a checkout
/// that didn't build the example). Honors `RESTACT_DATA_DIR` for persistence.
pub(crate) fn bootstrap_docs(state: &AppState, docs_dir: &str, render_wasm: &str, pdf_wasm: &str) {
    // Deploy a renderer verb on `docs` with a declared output media type. Each is
    // optional: if its wasm isn't built, we just skip that one.
    let deploy_renderer = |route: &str, path: &str, produces: &str| -> bool {
        let wasm = match std::fs::read(path) {
            Ok(b) => b,
            Err(_) => return false,
        };
        ensure_backing_object(state, route);
        match state.exec.deploy(
            route,
            &wasm,
            DeployOptions {
                kind: VerbKind::Function,
                limits: Limits::default(),
                allowed_calls: HashSet::new(),
                source_media_type: "application/wasm".to_string(),
                policy: Policy::default_for("anonymous"),
                grant_compose: false,
                grant_data: true,
                grant_event: true,
                grant_llm: true,
                produces: Some(produces.to_string()),
                description: None,
                runs_as_owner: false,
                invoker_grant: false,
                // Bootstrap-time deploys are host-owned, not caller-attributable
                // (ADR-0089): `deployed_by` stays absent, same as an anonymous
                // deploy.
                paused: false,
                deployed_by: None,
                stamp: Default::default(),
            },
        ) {
            Ok(_) => true,
            Err(e) => {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_BOOT,
                    "warning: could not deploy {route}: {e}"
                );
                false
            }
        }
    };
    // The HTML renderer gates the demo (no renderer → nothing to show); the PDF
    // renderer is a bonus deployed alongside it when present.
    if !deploy_renderer("docs:renderHTML", render_wasm, "text/html") {
        return;
    }
    deploy_renderer("docs:renderPDF", pdf_wasm, "application/pdf");
    let anon = Principal::anonymous();
    let entries = match std::fs::read_dir(docs_dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    let mut loaded: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()).map(String::from) else {
            continue;
        };
        let Ok(content) = std::fs::read_to_string(&path) else { continue };
        let mut attrs = std::collections::BTreeMap::new();
        let title = doc_title(&content, &stem);
        attrs.insert("document".to_string(), content);
        attrs.insert("title".to_string(), title);
        match state.exec.object_put(&format!("docs/{stem}"), &anon, attrs, None) {
            Ok(_) => loaded.push(stem),
            Err(e) => tracing::warn!(
                target: crate::telemetry::facade::TARGET_BOOT,
                "warning: could not seed docs/{stem}: {e:?}"
            ),
        }
    }
    if !loaded.is_empty() {
        loaded.sort();
        println!("bootstrapped docs (docs:renderHTML): {}", loaded.join(", "));
    }
}

/// The ENTIRE startup bootstrap, env-configured: demo verbs, the JS/Python
/// runner registrations + example verbs, and the rendered docs. Factored out of
/// `main` so the operator clean-reset (`POST /admin/reset`, ADR-0047) re-runs
/// EXACTLY the sequence a process restart would — reseed drift between startup
/// and reset is impossible by construction. Every step stays best-effort and
/// idempotent (content-addressed deploys + write-through records).
pub(crate) fn bootstrap_all(state: &AppState) {
    let demo_path = std::env::var("RESTACT_DEMO_WASM")
        .unwrap_or_else(|_| "examples/demo/target/wasm32-wasip1/release/demo.wasm".to_string());
    if let Err(e) = bootstrap_demo(state, &demo_path) {
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_BOOT,
            "warning: could not bootstrap demo from {demo_path}: {e}"
        );
    }
    // Register the embedded-QuickJS JavaScript runtime (ADR-0024), if built, and
    // pre-deploy the JS example verbs (the same sources the playground offers).
    let js_runner = std::env::var("RESTACT_JS_RUNNER_WASM").unwrap_or_else(|_| {
        "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm".to_string()
    });
    bootstrap_js_runner(state, &js_runner);
    let site_examples =
        format!("{}/examples", std::env::var("RESTACT_SITE_DIR").unwrap_or_else(|_| "site".into()));
    bootstrap_js_examples(state, &site_examples);
    // Register the embedded-monty Python runtime (ADR-0025), if built, and
    // pre-deploy the Python example verbs (the same sources the playground offers).
    let py_runner = std::env::var("RESTACT_PY_RUNNER_WASM").unwrap_or_else(|_| {
        "examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm".to_string()
    });
    bootstrap_py_runner(state, &py_runner);
    bootstrap_py_examples(state, &site_examples);
    // Dogfood the object-data capability: render the project's own docs through
    // a sandboxed verb (ADR-0023). Skipped if the renderer isn't built.
    let docs_dir = std::env::var("RESTACT_DOCS_DIR").unwrap_or_else(|_| "docs".to_string());
    let render_wasm = std::env::var("RESTACT_RENDER_WASM").unwrap_or_else(|_| {
        "examples/render-html/target/wasm32-wasip1/release/render_html.wasm".to_string()
    });
    let pdf_wasm = std::env::var("RESTACT_RENDER_PDF_WASM").unwrap_or_else(|_| {
        "examples/render-pdf/target/wasm32-wasip1/release/render_pdf.wasm".to_string()
    });
    bootstrap_docs(state, &docs_dir, &render_wasm, &pdf_wasm);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doc_title_prefers_first_h1_then_falls_back_to_stem() {
        // First H1 (after optional leading whitespace) becomes the title.
        assert_eq!(doc_title("# Concepts\n\nbody", "concepts"), "Concepts — REST:ACT");
        assert_eq!(doc_title("intro\n   # Later Heading\n", "x"), "Later Heading — REST:ACT");
        // No H1 → the file stem is used.
        assert_eq!(doc_title("no heading here", "readme"), "readme — REST:ACT");
        // A `#` without the required trailing space is not an H1.
        assert_eq!(doc_title("#nospace", "stem"), "stem — REST:ACT");
    }
}
