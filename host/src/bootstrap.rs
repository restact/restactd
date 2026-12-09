//! Startup bootstrap wiring (best-effort, idempotent).
//!
//! Deploys the demo component, registers the shared interpreter runtimes (JS via
//! QuickJS / Python via monty) when their components are present, pre-deploys the
//! playground example verbs, and dogfoods the object-data capability by seeding
//! the project's own docs pages (an explicit list, not every `docs/*.md`) and deploying the markdown renderer. Every step
//! degrades gracefully when an artifact is absent — a fresh checkout that skipped
//! the example builds just starts with fewer verbs.

use crate::auth::Principal;
use crate::install_layout::{self, Pin, RunnerChoice, Tier};
use crate::policy::Policy;
use crate::store;
use crate::wasm_exec::{CompileLimit, DeployOptions, Limits, VerbKind};
use crate::AppState;

/// Source-language media types for the interpreted scripting tiers (ADR-0010).
/// The executable representation is always `application/wasm`; these name the
/// non-wasm *source* languages a shared interpreter runtime is registered for:
/// JavaScript via the QuickJS runner (ADR-0024) and Python via the monty runner
/// (ADR-0025).
const MEDIA_JS: &str = "text/javascript";
const MEDIA_PY: &str = "text/x-python";
const MEDIA_WASM: &str = "application/wasm";

/// The docs pages the bootstrap seeds as `docs/<stem>` objects: top-level files of the docs
/// directory, by stem. Nothing else in that directory is seeded, whatever `RESTACT_DOCS_DIR`
/// points at. `site/docs.html` (its `DOCS` array) and `scripts/seed-docs.sh` name the same
/// pages; this const is the source of truth and a test fails when they drift.
pub(crate) const SEEDED_DOCS: &[&str] = &["README", "architecture", "authoring-verbs", "building-applications", "cli", "configuration", "development", "http-api"];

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

/// One verb the bootstrap deploys: its route, the file it comes from, and how it is deployed.
/// The server's bootstrap and the ancestry audit (ADR-0118 D11) both read this description, so
/// neither keeps a second list of routes, files or options.
#[derive(Clone)]
pub(crate) struct BootVerb {
    pub(crate) route: String,
    /// The wasm component or the interpreted source.
    pub(crate) file: String,
    /// `application/wasm`, or the source language the shared runner interprets.
    pub(crate) media: &'static str,
    kind: VerbKind,
    allowed_calls: &'static [&'static str],
    grant_compose: bool,
    produces: Option<&'static str>,
}

impl BootVerb {
    fn new(route: &str, file: String, media: &'static str, kind: VerbKind) -> Self {
        BootVerb { route: route.to_string(), file, media, kind, allowed_calls: &[], grant_compose: false, produces: None }
    }

    /// Bootstrap deploys are host-owned, anonymous and not caller-attributable (ADR-0089).
    fn options(&self) -> DeployOptions {
        DeployOptions {
            http: None,
            kind: self.kind,
            limits: Limits::default(),
            allowed_calls: self.allowed_calls.iter().map(|c| c.to_string()).collect(),
            source_media_type: self.media.to_string(),
            policy: Policy::default_for("anonymous"),
            grant_compose: self.grant_compose,
            grant_data: true,
            grant_event: true,
            grant_llm: true,
            produces: self.produces.map(String::from),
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

    /// [`options`](Self::options) for a deploy on `state`: a script verb is granted `llm`
    /// only when the host offers `llm-connector`.
    fn options_on(&self, state: &AppState) -> DeployOptions {
        let mut o = self.options();
        o.grant_llm = o.grant_llm && (self.media == MEDIA_WASM || crate::egress::llm_connector_available(state.egress.as_ref()));
        o
    }

    /// Is `rec` exactly the record this bootstrap deploy writes for this file, whose content hash
    /// is `hash`? Everything `options()` and the file decide is compared: kind, limits, code hash
    /// and media type, allowed calls, the policy (owner and the three ACLs), the effective grants
    /// (the record keeps the declared grants, so each is the option itself), produces, no HTTP declaration, description, the declared input/output
    /// schemas, runs-as-owner, invoker, paused, deployer and delegation state, and no declared data
    /// property. The times, the provenance of the version and the history ring are not compared.
    pub(crate) fn matches_record(&self, hash: &str, rec: &store::DeploymentRecord) -> bool {
        use crate::policy::render_subjects;
        // Exhaustive on purpose: a new record field must be classed compared or excluded here.
        // Excluded: `imports` (derived from the component or runner), the runner `sha256` of a source verb (shared by every script verb, derived by
        // the host), the three times and the history ring.
        let store::DeploymentRecord {
            route: _,
            kind,
            sha256,
            fuel,
            memory_bytes,
            wall_clock_ms,
            allowed_calls,
            // Derived at the write from the registry, like `imports`.
            action_calls: _,
            imports: _,
            source_media_type,
            created_at_unix: _,
            owner,
            read,
            execute,
            write,
            granted_compose,
            granted_data,
            granted_event,
            granted_llm,
            http,
            produces,
            description,
            requires,
            input_schema,
            output_schema,
            source_sha256,
            // Derived by the host at the write, like `imports`.
            component: _,
            data_properties,
            runs_as_owner,
            invoker_grant,
            paused,
            deployed_by,
            first_deployed_at_unix: _,
            code_deployed_at_unix: _,
            history: _,
            delegation,
            code_written_by,
            declarations_written_by,
            props_written_by,
        } = rec;
        let o = self.options();
        let source = self.media != MEDIA_WASM;
        let code = if source { source_sha256.as_deref() == Some(hash) } else { sha256 == hash && source_sha256.is_none() };
        let mut calls: Vec<String> = o.allowed_calls.iter().cloned().collect();
        calls.sort();
        code && http.is_none() && *kind == o.kind.as_str()
            && (*fuel, *memory_bytes, *wall_clock_ms) == (o.limits.fuel, o.limits.memory_bytes, o.limits.wall_clock_ms)
            && *allowed_calls == calls
            && *source_media_type == o.source_media_type
            && *owner == o.policy.owner
            && *read == render_subjects(&o.policy.read)
            && *execute == render_subjects(&o.policy.execute)
            && *write == render_subjects(&o.policy.write)
            && *granted_compose == o.grant_compose
            && *granted_data == o.grant_data
            && *granted_event == o.grant_event
            // Not exact for a script verb's `llm`: the record reflects the connector at the last
            // boot, not this (possibly offline) audit's environment, and a narrower grant can do less.
            && (*granted_llm == o.grant_llm || (source && !*granted_llm))
            && *produces == o.produces
            && *description == o.description
            && *requires == o.requires
            && input_schema.as_ref() == o.schemas.input.as_deref()
            && output_schema.as_ref() == o.schemas.output.as_deref()
            && *runs_as_owner == o.runs_as_owner
            && *invoker_grant == o.invoker_grant
            && *paused == o.paused
            && *deployed_by == o.deployed_by
            && [code_written_by, declarations_written_by, props_written_by].into_iter().all(|w| *w == o.deployed_by)
            && data_properties.is_empty()
            && delegation.is_empty()
    }

    /// The sha256 a deployment record holds for this file's current content: `sha256` for a
    /// component, `source_sha256` for interpreted source. `None` when the file cannot be read.
    pub(crate) fn code_hash(&self) -> Option<String> {
        std::fs::read(&self.file).ok().map(|b| store::sha256_hex(&b))
    }
}

/// One `docs/<stem>` object the bootstrap writes: the stem and the attributes exactly as stored.
pub(crate) struct BootDoc {
    pub(crate) stem: String,
    pub(crate) attrs: crate::store::Attrs,
}

/// The files and directories the bootstrap reads, each from the environment variable the server
/// reads, with the same default.
pub(crate) struct BootPaths {
    /// `RESTACT_EXAMPLES`: whether the example content (demo verbs, JS and Python example verbs,
    /// docs objects, renderers) is seeded at all. The one place the switch is read, so the server
    /// and the ancestry audit cannot disagree. The runner registrations do not depend on it.
    pub(crate) examples: bool,
    /// In an installed layout (release.md 5.1, resolved once per process by `install_layout::layout`)
    /// the demo, site and docs paths below are `None` unless their variable is set: an installed
    /// binary never seeds from its working directory.
    pub(crate) demo_wasm: Option<String>,
    pub(crate) js_runner: RunnerChoice,
    pub(crate) py_runner: RunnerChoice,
    pub(crate) site_examples: Option<String>,
    pub(crate) docs_dir: Option<String>,
    pub(crate) render_wasm: Option<String>,
    pub(crate) pdf_wasm: Option<String>,
}

impl BootPaths {
    pub(crate) fn from_env() -> Self {
        let layout = install_layout::layout().clone();
        let env = |k: &str| std::env::var(k).ok();
        let default = |k: &str, d: &str| {
            install_layout::bootstrap_default(&layout, env(k).as_deref(), d).map(|p| p.to_string_lossy().into_owned())
        };
        BootPaths {
            examples: crate::env_bool("RESTACT_EXAMPLES"),
            demo_wasm: default("RESTACT_DEMO_WASM", "examples/demo/target/wasm32-wasip1/release/demo.wasm"),
            js_runner: install_layout::runner_choice(Tier::Js, env("RESTACT_JS_RUNNER_WASM").as_deref(), &layout),
            py_runner: install_layout::runner_choice(Tier::Py, env("RESTACT_PY_RUNNER_WASM").as_deref(), &layout),
            site_examples: default("RESTACT_SITE_DIR", "site").map(|d| format!("{d}/examples")),
            docs_dir: default("RESTACT_DOCS_DIR", "docs"),
            render_wasm: default("RESTACT_RENDER_WASM", "examples/render-html/target/wasm32-wasip1/release/render_html.wasm"),
            pdf_wasm: default("RESTACT_RENDER_PDF_WASM", "examples/render-pdf/target/wasm32-wasip1/release/render_pdf.wasm"),
        }
    }

    /// `demo:run`, which may call `demo:other`, and `demo:other`.
    pub(crate) fn demo_verbs(&self) -> Vec<BootVerb> {
        let Some(demo_wasm) = &self.demo_wasm else { return Vec::new() };
        let mk = |route: &str, calls: &'static [&'static str]| BootVerb {
            allowed_calls: calls,
            grant_compose: true,
            ..BootVerb::new(route, demo_wasm.clone(), MEDIA_WASM, VerbKind::Action)
        };
        vec![mk("demo:run", &["demo:other"]), mk("demo:other", &[])]
    }

    fn example_verbs(&self, media: &'static str, table: &[(&str, &str, VerbKind)]) -> Vec<BootVerb> {
        let Some(dir) = &self.site_examples else { return Vec::new() };
        table
            .iter()
            .map(|(file, route, kind)| BootVerb::new(route, format!("{dir}/{file}"), media, *kind))
            .collect()
    }

    /// The JavaScript example verbs of the playground (`site/examples/*.js`).
    pub(crate) fn js_verbs(&self) -> Vec<BootVerb> {
        self.example_verbs(
            MEDIA_JS,
            &[
                ("hello.js", "hello:greet", VerbKind::Function),
                ("whoami.js", "whoami:me", VerbKind::Function),
                ("counter.js", "counters/{id}:increment", VerbKind::Action),
            ],
        )
    }

    /// The Python example verbs (`site/examples/*.py`), on routes distinct from the JS ones.
    pub(crate) fn py_verbs(&self) -> Vec<BootVerb> {
        self.example_verbs(
            MEDIA_PY,
            &[
                ("hello.py", "hello-py:greet", VerbKind::Function),
                ("whoami.py", "whoami-py:me", VerbKind::Function),
                ("counter.py", "counters-py/{id}:increment", VerbKind::Action),
            ],
        )
    }

    /// The markdown renderers on `docs`: HTML first (it gates the docs demo), then PDF.
    /// Empty without the HTML renderer's path; the PDF one is an optional second entry.
    pub(crate) fn render_verbs(&self) -> Vec<BootVerb> {
        let mk = |route: &str, file: &str, produces: &'static str| BootVerb {
            produces: Some(produces),
            ..BootVerb::new(route, file.to_string(), MEDIA_WASM, VerbKind::Function)
        };
        let Some(html) = &self.render_wasm else { return Vec::new() };
        let mut v = vec![mk("docs:renderHTML", html, "text/html")];
        if let Some(pdf) = &self.pdf_wasm {
            v.push(mk("docs:renderPDF", pdf, "application/pdf"));
        }
        v
    }

    /// The `docs/<stem>` objects the bootstrap writes: one per page named in [`SEEDED_DOCS`] that
    /// exists as `<docs dir>/<stem>.md`, with the attributes `{document, title}`. A listed page
    /// that is missing or unreadable is skipped, and a `.md` file not on the list is never seeded.
    /// Empty when the HTML renderer is unreadable (the docs demo is skipped without it).
    pub(crate) fn docs(&self) -> Vec<BootDoc> {
        let (Some(render_wasm), Some(docs_dir)) = (&self.render_wasm, &self.docs_dir) else { return Vec::new() };
        if std::fs::metadata(render_wasm).is_err() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for stem in SEEDED_DOCS {
            let path = std::path::Path::new(docs_dir).join(format!("{stem}.md"));
            let Ok(content) = std::fs::read_to_string(&path) else { continue };
            let mut attrs = std::collections::BTreeMap::new();
            let title = doc_title(&content, stem);
            attrs.insert("document".to_string(), content.into());
            attrs.insert("title".to_string(), title.into());
            out.push(BootDoc { stem: (*stem).to_string(), attrs });
        }
        out.sort_by(|a, b| a.stem.cmp(&b.stem));
        out
    }
}

/// What a startup bootstrap with these paths writes into a store, as the ancestry audit compares
/// it (ADR-0118 D11): derived from the same [`BootPaths`] description the server deploys from.
pub(crate) struct Seeds {
    /// Object path to the user attributes it is written with: a backing object holds none, a doc
    /// holds `{document, title}`.
    pub(crate) objects: std::collections::BTreeMap<String, crate::store::Attrs>,
    /// Canonical route to the bootstrap verb and the sha256 of its file's content.
    pub(crate) verbs: std::collections::BTreeMap<String, (BootVerb, String)>,
    /// Objects a bootstrap action verb is bound to by a `{id}` segment directly below them
    /// (`counters` for `counters/{id}:increment`), with the canonical routes of those verbs: a caller's own `counters/<id>` is an instance
    /// of that binding, not a stray write.
    pub(crate) instances: std::collections::BTreeMap<String, Vec<String>>,
}

impl BootPaths {
    /// What startup writes, given the files that are readable now. The backing objects are the
    /// ones `ensure_backing_object` creates in a coupled binding mode; in `implicit` mode it
    /// creates none, so listing them there is a harmless superset (an object that is absent
    /// matches nothing). A file that cannot be read
    /// contributes nothing, so everything it would have seeded stays unmatched.
    pub(crate) fn seeds(&self) -> Seeds {
        let mut seeds = Seeds { objects: Default::default(), verbs: Default::default(), instances: Default::default() };
        if !self.examples {
            return seeds;
        }
        let mut verbs = self.demo_verbs();
        verbs.extend(self.js_verbs());
        verbs.extend(self.py_verbs());
        // The renderers gate on the HTML one, as `bootstrap_docs` does.
        let render = self.render_verbs();
        if render.first().is_some_and(|v| v.code_hash().is_some()) {
            verbs.extend(render);
        }
        for v in verbs {
            let Some(hash) = v.code_hash() else { continue };
            if let Some(anchor) = crate::registry::concrete_ancestor(&v.route) {
                let bound_by_id = v.kind == VerbKind::Action
                    && v.route.strip_prefix(anchor.as_str()).is_some_and(|r| r.starts_with("/{") && r.matches('/').count() == 1);
                if bound_by_id {
                    seeds.instances.entry(anchor.clone()).or_default().push(crate::registry::canonical_route(&v.route));
                }
                seeds.objects.entry(anchor).or_default();
            }
            seeds.verbs.insert(crate::registry::canonical_route(&v.route), (v, hash));
        }
        for d in self.docs() {
            seeds.objects.insert(format!("docs/{}", d.stem), d.attrs);
        }
        seeds
    }
}

pub(crate) fn bootstrap_demo(state: &AppState, path: &str) -> anyhow::Result<()> {
    let bytes = std::fs::read(path)?;
    // Deploy is idempotent (content-addressed + write-through), so re-running
    // bootstrap over a durable store just refreshes the same records. The demo
    // verbs are anonymous-owned with the default public-execute policy.
    let paths = BootPaths { demo_wasm: Some(path.to_string()), ..BootPaths::from_env() };
    for v in paths.demo_verbs() {
        ensure_backing_object(state, &v.route);
        state.exec.deploy(&v.route, &bytes, v.options_on(state))?;
    }
    println!("bootstrapped verbs: demo:run -> {{demo:other}}, demo:other");
    Ok(())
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

/// Pre-deploy the JavaScript example verbs (`hello:greet`, the counter on
/// `counters/{id}`) from `dir` — the same `site/examples/*.js` the playground
/// offers — so discovery and the demos page are non-empty on first load. Skipped
/// per-example if the file is absent or the JS runtime isn't registered.
pub(crate) fn bootstrap_js_examples(state: &AppState, dir: &str) {
    let paths = BootPaths { site_examples: Some(dir.to_string()), ..BootPaths::from_env() };
    let mut done = Vec::new();
    for v in paths.js_verbs() {
        let Ok(bytes) = std::fs::read(&v.file) else { continue };
        ensure_backing_object(state, &v.route);
        // A host-shipped file: validated outside the upload window, so a slow node still seeds it (ADR-0123).
        match state.exec.deploy_source_trusted(&v.route, &bytes, v.options_on(state)) {
            Ok(_) => done.push(v.route.clone()),
            Err(e) => {
                let route = &v.route;
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_GUEST_BOOT,
                    "warning: could not bootstrap JS example '{route}': {e}"
                )
            }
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
    let paths = BootPaths { site_examples: Some(dir.to_string()), ..BootPaths::from_env() };
    let mut done = Vec::new();
    for v in paths.py_verbs() {
        let Ok(bytes) = std::fs::read(&v.file) else { continue };
        ensure_backing_object(state, &v.route);
        // A host-shipped file: validated outside the upload window, so a slow node still seeds it (ADR-0123).
        match state.exec.deploy_source_trusted(&v.route, &bytes, v.options_on(state)) {
            Ok(_) => done.push(v.route.clone()),
            Err(e) => {
                let route = &v.route;
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_GUEST_BOOT,
                    "warning: could not bootstrap Python example '{route}': {e}"
                )
            }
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

/// Dogfood the object-data capability (ADR-0023): load the listed docs pages
/// (`SEEDED_DOCS`) as object data under `docs/<name>` and deploy the markdown
/// renderer on `docs`. Then `GET /v1/docs/<name>` returns the stored markdown as
/// JSON and `GET /v1/docs/<name>:renderHTML` returns it rendered to HTML by a
/// sandboxed REST:ACT verb (resolved on `docs` via the inheritance walk).
/// Skipped gracefully if the renderer wasm or the docs dir is absent (a checkout
/// that didn't build the example). Honors `RESTACT_DATA_DIR` for persistence.
pub(crate) fn bootstrap_docs(state: &AppState, docs_dir: &str, render_wasm: &str, pdf_wasm: Option<&str>) {
    let paths = BootPaths {
        docs_dir: Some(docs_dir.to_string()),
        render_wasm: Some(render_wasm.to_string()),
        pdf_wasm: pdf_wasm.map(str::to_string),
        ..BootPaths::from_env()
    };
    // Deploy a renderer verb on `docs` with a declared output media type. Each is
    // optional: if its wasm isn't built, we just skip that one.
    let deploy_renderer = |v: &BootVerb| -> bool {
        let Ok(wasm) = std::fs::read(&v.file) else { return false };
        ensure_backing_object(state, &v.route);
        match state.exec.deploy(&v.route, &wasm, v.options_on(state)) {
            Ok(_) => true,
            Err(e) => {
                let route = &v.route;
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
    let renderers = paths.render_verbs();
    let Some(html) = renderers.first() else { return };
    if !deploy_renderer(html) {
        return;
    }
    if let Some(pdf) = renderers.get(1) {
        deploy_renderer(pdf);
    }
    let anon = Principal::anonymous();
    let mut loaded: Vec<String> = Vec::new();
    for doc in paths.docs() {
        match state.exec.object_put(&format!("docs/{}", doc.stem), &anon, doc.attrs, None) {
            Ok(_) => loaded.push(doc.stem),
            Err(e) => {
                let stem = &doc.stem;
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_BOOT,
                    "warning: could not seed docs/{stem}: {e:?}"
                )
            }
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
pub(crate) fn bootstrap_all(state: &AppState, turn: CompileTurn) -> Result<(), crate::seed::SeedError> {
    // A reseed compiles under the lease the reset already holds, at the parallel thread count, and every
    // compile site in the sequence rides on it: none asks the scheduler (ADR-0164 D3, D4).
    let _reseed = match turn {
        CompileTurn::Boot => None,
        CompileTurn::Reseed(lease) => Some(Reseed::begin(lease)),
    };
    // The seed directories are read and checked before anything is written, so a refused plan leaves the store as it was.
    let seeds = match crate::seed::dirs_from_env()? {
        dirs if dirs.is_empty() => None,
        dirs => Some(crate::seed::plan(&crate::write_rules::WriteRules::from_state(state), &dirs)?),
    };
    // Taken first so a hook the seeding writes fire sees the set, and again once the runners
    // have registered, since they change `source-languages`.
    crate::discovery::refresh_advertised_features(state);
    bootstrap_content(state);
    crate::discovery::refresh_advertised_features(state);
    match seeds {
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

fn bootstrap_content(state: &AppState) {
    let paths = BootPaths::from_env();
    let tier = |t: Tier, choice: &RunnerChoice| bootstrap_tier(state, t, choice, &tier_pin(t));
    // The scripting-tier runners are not example content: they register whenever built.
    if !paths.examples {
        tier(Tier::Js, &paths.js_runner);
        tier(Tier::Py, &paths.py_runner);
        return;
    }
    // In an installed layout each of these steps runs only when its own variable is set.
    if let Some(demo_path) = &paths.demo_wasm {
        if let Err(e) = bootstrap_demo(state, demo_path) {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_BOOT,
                "warning: could not bootstrap demo from {demo_path}: {e}"
            );
        }
    }
    // Register the embedded-QuickJS JavaScript runtime (ADR-0024), if built, and
    // pre-deploy the JS example verbs (the same sources the playground offers).
    tier(Tier::Js, &paths.js_runner);
    if let Some(dir) = &paths.site_examples {
        bootstrap_js_examples(state, dir);
    }
    // Register the embedded-monty Python runtime (ADR-0025), if built, and
    // pre-deploy the Python example verbs (the same sources the playground offers).
    tier(Tier::Py, &paths.py_runner);
    if let Some(dir) = &paths.site_examples {
        bootstrap_py_examples(state, dir);
    }
    // Dogfood the object-data capability: render the project's own docs through
    // a sandboxed verb (ADR-0023). Skipped if the renderer isn't built.
    if let (Some(docs_dir), Some(render)) = (&paths.docs_dir, &paths.render_wasm) {
        bootstrap_docs(state, docs_dir, render, paths.pdf_wasm.as_deref());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stored record for a JS bootstrap verb written exactly the way `options()` deploys it: the
    /// declared grants, whatever the verb imports.
    fn stored_like(v: &BootVerb, hash: &str) -> store::DeploymentRecord {
        let o = v.options();
        let mut calls: Vec<String> = o.allowed_calls.iter().cloned().collect();
        calls.sort();
        serde_json::from_value(serde_json::json!({
            "route": v.route, "kind": o.kind.as_str(), "sha256": "runner", "source_sha256": hash,
            "fuel": o.limits.fuel, "memory_bytes": o.limits.memory_bytes, "wall_clock_ms": o.limits.wall_clock_ms,
            "allowed_calls": calls, "source_media_type": v.media, "owner": "anonymous",
            "granted_compose": o.grant_compose, "granted_data": o.grant_data, "granted_event": o.grant_event, "granted_llm": o.grant_llm,
            "produces": v.produces,
        }))
        .unwrap()
    }

    fn rec_grant(rec: &store::DeploymentRecord, grant: &str) -> bool {
        match grant {
            "granted_compose" => rec.granted_compose,
            "granted_data" => rec.granted_data,
            _ => rec.granted_event,
        }
    }

    #[test]
    fn the_hosts_own_call_lists_are_canonical() {
        let mut paths = BootPaths::from_env();
        paths.demo_wasm = Some("demo.wasm".into());
        let verbs: Vec<BootVerb> =
            [paths.demo_verbs(), paths.js_verbs(), paths.py_verbs(), paths.render_verbs()].into_iter().flatten().collect();
        assert!(verbs.iter().any(|v| !v.allowed_calls.is_empty()), "control: some boot verb declares a call");
        for v in &verbs {
            for c in v.allowed_calls {
                assert_eq!(crate::write_rules::canonical_call_entry(c), *c, "{} declares '{c}' in a non-canonical spelling", v.route);
            }
        }
    }

    #[test]
    fn a_record_that_declares_http_is_not_the_hosts_own_verb() {
        let paths = BootPaths::from_env();
        let v = paths.js_verbs().into_iter().find(|v| v.route.contains("counters")).unwrap();
        let mut rec = stored_like(&v, "h");
        assert!(v.matches_record("h", &rec), "control: the record the bootstrap deploy writes");
        rec.http = Some(crate::http_verb::HttpDecl::default());
        assert!(!v.matches_record("h", &rec), "a bootstrap route someone redeclared as an HTTP verb is not the host's own");
    }

    #[test]
    fn matches_record_is_exact_on_what_the_deploy_writes() {
        let paths = BootPaths::from_env();
        let v = paths.js_verbs().into_iter().find(|v| v.route.contains("counters")).unwrap();
        let rec = stored_like(&v, "h");
        assert!(v.matches_record("h", &rec), "the record the bootstrap deploy writes");
        assert!(!v.matches_record("other", &rec), "other source bytes");
        let mut r = rec.clone();
        r.allowed_calls.push("demo:run".into());
        assert!(!v.matches_record("h", &r), "other allowed calls");
        let mut r = rec.clone();
        r.runs_as_owner = true;
        assert!(!v.matches_record("h", &r), "runs as owner");
        let mut r = rec.clone();
        r.invoker_grant = true;
        assert!(!v.matches_record("h", &r), "invoker grant");
        let mut r = rec.clone();
        r.paused = true;
        assert!(!v.matches_record("h", &r), "paused");
        let mut r = rec.clone();
        r.owner = "alice".into();
        assert!(!v.matches_record("h", &r), "owner");
        let mut r = rec.clone();
        r.read = vec!["alice".into()];
        assert!(!v.matches_record("h", &r), "read ACL");
        let mut r = rec.clone();
        r.produces = Some("text/html".into());
        assert!(!v.matches_record("h", &r), "produces");
        let mut r = rec.clone();
        r.description = Some("x".into());
        assert!(!v.matches_record("h", &r), "description");
        let mut r = rec.clone();
        r.input_schema = Some(serde_json::json!(true));
        assert!(!v.matches_record("h", &r), "input schema");
        let mut r = rec.clone();
        r.output_schema = Some(serde_json::json!(true));
        assert!(!v.matches_record("h", &r), "output schema");
        let mut r = rec.clone();
        r.deployed_by = Some("alice".into());
        assert!(!v.matches_record("h", &r), "deployer");
        let mut r = rec.clone();
        r.fuel += 1;
        assert!(!v.matches_record("h", &r), "limits");
        let mut r = rec.clone();
        r.kind = if r.kind == "action" { "function".into() } else { "action".into() };
        assert!(!v.matches_record("h", &r), "kind");
        let mut r = rec.clone();
        r.execute = vec!["alice".into()];
        assert!(!v.matches_record("h", &r), "execute ACL");
        let mut r = rec.clone();
        r.write = vec!["alice".into()];
        assert!(!v.matches_record("h", &r), "write ACL");
        // `granted_llm` is not exact for a script verb; the tolerance test below covers it.
        for grant in ["granted_compose", "granted_data", "granted_event"] {
            // The record stores the opposite of the grant the deploy declares.
            let mut j = serde_json::to_value(&rec).unwrap();
            j[grant] = serde_json::json!(!rec_grant(&rec, grant));
            let r: store::DeploymentRecord = serde_json::from_value(j).unwrap();
            assert!(!v.matches_record("h", &r), "{grant}");
        }
        let mut j = serde_json::to_value(&rec).unwrap();
        j["data_properties"] = serde_json::json!([{"name": "x"}]);
        let r: store::DeploymentRecord = serde_json::from_value(j).unwrap();
        assert!(!v.matches_record("h", &r), "a declared data property");
        let mut j = serde_json::to_value(&rec).unwrap();
        j["delegation"] = serde_json::json!({"stamp": {"grant": "g", "actor": "a", "subject": "s"}});
        let r: store::DeploymentRecord = serde_json::from_value(j).unwrap();
        assert!(!v.matches_record("h", &r), "an elevated-code stamp");
        let mut r = rec;
        r.created_at_unix = 7;
        r.first_deployed_at_unix = Some(7);
        assert!(v.matches_record("h", &r), "times are not compared");
    }

    /// A boot install records no writer, so a record that names one was written by a principal's request.
    #[test]
    fn matches_record_refuses_a_record_a_principal_wrote() {
        let paths = BootPaths::from_env();
        let v = paths.js_verbs().into_iter().find(|v| v.route.contains("counters")).unwrap();
        let rec = stored_like(&v, "h");
        assert_eq!(rec.deployed_by, None, "control: a boot install has no deployer");
        assert!(v.matches_record("h", &rec), "control: the unmodified install matches");
        for field in ["code_written_by", "declarations_written_by", "props_written_by"] {
            let mut j = serde_json::to_value(&rec).unwrap();
            j[field] = serde_json::json!("alice");
            let r: store::DeploymentRecord = serde_json::from_value(j).unwrap();
            assert!(!v.matches_record("h", &r), "{field} set to a principal: the install is redeployed, which clears it");
        }
    }

    /// A script verb's stored `llm` may be narrower than the declared grant (the connector
    /// was absent at that boot); a wasm verb's must match exactly.
    #[test]
    fn matches_record_tolerates_a_withheld_llm_only_for_a_script_verb() {
        let with_llm = |v: &BootVerb, granted: bool| {
            let mut j = serde_json::to_value(stored_like(v, "h")).unwrap();
            j["granted_llm"] = serde_json::json!(granted);
            serde_json::from_value::<store::DeploymentRecord>(j).unwrap()
        };
        let mut v = BootVerb::new("demo:x", "x".to_string(), MEDIA_JS, VerbKind::Action);
        assert!(v.matches_record("h", &with_llm(&v, true)), "script, granted");
        assert!(v.matches_record("h", &with_llm(&v, false)), "script, withheld");
        v.media = MEDIA_WASM;
        let mut j = serde_json::to_value(with_llm(&v, false)).unwrap();
        j["sha256"] = serde_json::json!("h");
        j["source_sha256"] = serde_json::Value::Null;
        j["source_media_type"] = serde_json::json!(MEDIA_WASM);
        let r: store::DeploymentRecord = serde_json::from_value(j).unwrap();
        assert!(!v.matches_record("h", &r), "a wasm verb stored without the llm it should hold");
    }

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
