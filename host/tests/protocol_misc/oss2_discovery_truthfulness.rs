//! Discovery advertises only what the host honours (oss-batch2, track N1).
//!
//! Black-box: every case boots the real `restactd` binary (the `c7a_host` harness) and reads the
//! discovery document, so the pins hold on a refactor of how the advert is computed.
//!
//! * restact#388: the `object-binding` token names the COUPLED binding mode (`strict`).
//!   An `implicit` host must not advertise it.
//! * restact#424: `RESTACT_DISABLE_EVENTS` is read through one parse (the `parse_switch`
//!   conventions: trimmed, case-insensitive, `1/true/on/yes` and `0/false/off/no`), so discovery
//!   never advertises eventing the host has switched off.
//! * restact#313: `targeted-invalidation` is advertised only where the read-set is real. Under
//!   `RESTACT_ISOLATION=process` the worker's reads never reach the parent, so the token is either
//!   absent or the `Restact-Read-Set` header is truthful; the test accepts either fix.
//! * restact#516: a runner pin mismatch withdraws the script tier for NEW deploys (415) and from
//!   discovery, while a verb already deployed keeps the runner it was deployed with.
//!
//! The runner cases need the built runner components (`scripts/build-js-runner.sh`,
//! `scripts/build-py-runner.sh`); without one they skip, and `RESTACT_REQUIRE_JS=1` /
//! `RESTACT_REQUIRE_PY=1` turn the skip into a failure.

use crate::c7a_host;

use c7a_host::{http, status_of, HostProc};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

fn discovery(host: &HostProc) -> serde_json::Value {
    let body = http()
        .get(&format!("{}/.well-known/restact", host.base))
        .call()
        .expect("discovery")
        .into_body()
        .read_to_string()
        .expect("discovery body");
    serde_json::from_str(&body).expect("discovery json")
}

fn features(doc: &serde_json::Value) -> Vec<String> {
    doc["service"]["features"]
        .as_array()
        .expect("service.features")
        .iter()
        .map(|v| v.as_str().expect("feature string").to_string())
        .collect()
}

fn languages(doc: &serde_json::Value) -> Vec<String> {
    doc["service"]["acceptedSourceLanguages"]
        .as_array()
        .expect("service.acceptedSourceLanguages")
        .iter()
        .map(|v| v.as_str().expect("language string").to_string())
        .collect()
}

// ---- restact#388: object-binding is advertised only under a coupled mode -------------------

fn object_binding_token_is_absent_under_implicit_and_present_under_strict() {
    for (mode, want_token) in [("implicit", false), ("strict", true)] {
        let host = HostProc::start(&[("RESTACT_OBJECT_BINDING", mode)]);
        let doc = discovery(&host);
        assert_eq!(doc["service"]["objectBinding"], mode, "the mode is always reported");
        let feats = features(&doc);
        assert_eq!(
            feats.iter().any(|f| f == "object-binding"),
            want_token,
            "mode {mode}: the object-binding token is advertised exactly when the mode is coupled; features: {feats:?}"
        );
    }
}

/// A host cannot be put in the removed mode: whatever the setting, the reported mode is `strict` or
/// `implicit`, never `auto-create`.
fn discovery_never_reports_auto_create_for_any_setting() {
    for raw in ["bogus", "AUTO-CREATE", "auto_create", "autocreate"] {
        let host = HostProc::start(&[("RESTACT_OBJECT_BINDING", raw)]);
        let mode = discovery(&host)["service"]["objectBinding"].as_str().map(str::to_string);
        assert!(matches!(mode.as_deref(), Some("implicit" | "strict") | None), "{raw}: reported {mode:?}");
    }
}

fn object_binding_token_is_absent_on_an_unconfigured_open_host() {
    // No auth, no RESTACT_OBJECT_BINDING: the draft's default for an open host is implicit.
    let host = HostProc::start(&[]);
    let doc = discovery(&host);
    assert_eq!(doc["service"]["objectBinding"], "implicit");
    assert!(!features(&doc).iter().any(|f| f == "object-binding"), "{:?}", features(&doc));
}

// ---- restact#424: one parse for RESTACT_DISABLE_EVENTS --------------------------------------

const EVENT_TOKENS: &[&str] = &[
    "event-subscriptions",
    "event-publish-policy",
    "ephemeral-events",
    "verb-subscriptions",
    "verb-subscriptions-read-gate",
    "targeted-invalidation",
];

fn disable_events_is_parsed_one_way_and_discovery_follows_it() {
    // Values the shared switch parser reads as ON: eventing is off, so no event token is advertised.
    for raw in ["1", "true", "TRUE", "True", " 1 ", "on", "ON", "yes"] {
        let host = HostProc::start(&[("RESTACT_DISABLE_EVENTS", raw)]);
        let feats = features(&discovery(&host));
        for tok in EVENT_TOKENS {
            assert!(
                !feats.iter().any(|f| f == tok),
                "RESTACT_DISABLE_EVENTS={raw:?} switches eventing off, yet discovery advertises {tok}; features: {feats:?}"
            );
        }
    }
}

fn disable_events_off_values_leave_eventing_advertised() {
    // Values the shared switch parser reads as OFF (and unset): eventing stays on.
    for raw in ["0", "false", "FALSE", "off", "no"] {
        let host = HostProc::start(&[("RESTACT_DISABLE_EVENTS", raw)]);
        let feats = features(&discovery(&host));
        for tok in EVENT_TOKENS {
            assert!(
                feats.iter().any(|f| f == tok),
                "RESTACT_DISABLE_EVENTS={raw:?} leaves eventing on, yet discovery omits {tok}; features: {feats:?}"
            );
        }
    }
}

// ---- restact#313: targeted-invalidation is truthful on both executor backends ---------------

const VIEW_SRC: &str = r#"function invoke(i){ return JSON.stringify({"kind":"text","text":String(obj.get("k"))}); }"#;
const UI_JSON: &str = "application/vnd.restact.ui+json";

fn js_runner_path() -> Option<PathBuf> {
    runner_path("RESTACT_JS_RUNNER_WASM", "js-runner", "js_runner.wasm")
}

fn py_runner_path() -> Option<PathBuf> {
    runner_path("RESTACT_PY_RUNNER_WASM", "py-runner", "py_runner.wasm")
}

fn runner_path(var: &str, dir: &str, file: &str) -> Option<PathBuf> {
    if let Ok(p) = std::env::var(var) {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return Some(pb);
        }
    }
    let default = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../examples/{dir}/target/wasm32-wasip2/release/{file}"));
    default.exists().then_some(default)
}

macro_rules! require_runner {
    ($path_fn:ident, $require_var:literal, $what:literal) => {
        match $path_fn() {
            Some(p) => p,
            None => {
                let msg = concat!($what, " runner component is not built (scripts/build-*-runner.sh)");
                if std::env::var($require_var).as_deref() == Ok("1") {
                    panic!(concat!($require_var, "=1 but {}"), msg);
                }
                eprintln!("SKIP: {msg}");
                return;
            }
        }
    };
}

fn deploy_source(host: &HostProc, route: &str, kind: &str, media: &str, extra: &str, src: &str) -> u16 {
    let url = format!(
        "{}/act/modules?verb={}&kind={kind}&lang={media}&wall_ms=30000{extra}",
        host.base,
        route.replace('{', "%7B").replace('}', "%7D"),
    );
    status_of(http().post(&url).header("Content-Type", media).send(src))
}

fn invoke_post(host: &HostProc, route_path: &str, body: &str) -> (u16, String) {
    match http().post(&format!("{}/act/{route_path}", host.base)).send(body) {
        Ok(r) => (r.status().as_u16(), r.into_body().read_to_string().unwrap_or_default()),
        Err(e) => panic!("transport: {e}"),
    }
}

/// With `targeted-invalidation` advertised, a `ui+json` view that reads an object MUST carry a
/// non-empty `Restact-Read-Set` (or the coarse header). Either the token is withheld on a backend
/// that cannot fill the read-set, or the header is real.
fn targeted_invalidation_is_truthful(isolation: Option<&str>) {
    let runner = require_runner!(js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript");
    let runner_s = runner.to_string_lossy().into_owned();
    let mut env = vec![("RESTACT_JS_RUNNER_WASM", runner_s.as_str())];
    if let Some(iso) = isolation {
        env.push(("RESTACT_ISOLATION", iso));
    }
    let host = HostProc::start(&env);
    let advertised = features(&discovery(&host)).iter().any(|f| f == "targeted-invalidation");
    if isolation.is_none() {
        assert!(advertised, "the in-process backend fills the read-set, so it advertises the token");
    }

    assert_eq!(host.put("/act/rs/a", r#"{"k":"v"}"#) / 100, 2);
    let produces = UI_JSON.replace('+', "%2B");
    assert_eq!(
        deploy_source(&host, "rs/{id}:view", "function", "text/javascript", &format!("&produces={produces}"), VIEW_SRC),
        201
    );
    let resp = http().get(&format!("{}/act/rs/a:view", host.base)).call().expect("invoke the view");
    assert_eq!(resp.status().as_u16(), 200);
    let header = |name: &str| resp.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
    let content_type = header("content-type").unwrap_or_default();
    assert!(content_type.starts_with(UI_JSON), "sanity: the view answers {UI_JSON}, got {content_type}");
    let exact = header("restact-read-set");
    let coarse = header("restact-read-set-coarse");
    if advertised {
        assert!(
            exact.as_deref().is_some_and(|s| s.contains("rs/a")) || coarse.is_some(),
            "targeted-invalidation is advertised, yet the ui+json view that read rs/a carried no read-set \
             (isolation={isolation:?}, Restact-Read-Set={exact:?}, coarse={coarse:?})"
        );
    }
}

fn targeted_invalidation_is_truthful_in_process() {
    targeted_invalidation_is_truthful(None);
}

fn targeted_invalidation_is_truthful_under_process_isolation() {
    targeted_invalidation_is_truthful(Some("process"));
}

// ---- restact#516: a runner pin mismatch withdraws the tier for new deploys ------------------

struct Tier {
    media: &'static str,
    runner_env: &'static str,
    pin_env: &'static str,
    old_src: &'static str,
    new_src: &'static str,
}

const JS: Tier = Tier {
    media: "text/javascript",
    runner_env: "RESTACT_JS_RUNNER_WASM",
    pin_env: "RESTACT_JS_RUNNER_SHA",
    old_src: r#"function invoke(i){ return "old:" + i; }"#,
    new_src: r#"function invoke(i){ return "new:" + i; }"#,
};

const PY: Tier = Tier {
    media: "text/x-python",
    runner_env: "RESTACT_PY_RUNNER_WASM",
    pin_env: "RESTACT_PY_RUNNER_SHA",
    old_src: "def invoke(i):\n    return 'old:' + i\n",
    new_src: "def invoke(i):\n    return 'new:' + i\n",
};

fn sha256_of(path: &std::path::Path) -> String {
    let bytes = std::fs::read(path).expect("read runner");
    Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// Boot 1 (no pin) deploys a script verb; boot 2 on the same data dir pins a hash the runner does
/// not match. The stored verb keeps working, a new deploy is refused 415, and discovery drops the tier.
fn pin_mismatch_withdraws_the_tier(tier: &Tier, runner: PathBuf, isolation: Option<&str>) {
    let data = tempfile::tempdir().expect("data dir");
    let runner_s = runner.to_string_lossy().into_owned();
    let mut env1 = vec![(tier.runner_env, runner_s.as_str())];
    if let Some(iso) = isolation {
        env1.push(("RESTACT_ISOLATION", iso));
    }
    {
        let host = HostProc::start_in(data.path(), &env1);
        assert!(languages(&discovery(&host)).iter().any(|l| l == tier.media), "boot 1 serves the tier");
        assert_eq!(deploy_source(&host, "pin:old", "action", tier.media, "", tier.old_src), 201);
        let (code, body) = invoke_post(&host, "pin:old", "x");
        assert_eq!((code, body.as_str()), (200, "old:x"), "the verb runs before the pin");
    }

    let wrong_pin = "0".repeat(64);
    let mut env2 = env1.clone();
    env2.push((tier.pin_env, wrong_pin.as_str()));
    let host = HostProc::start_in(data.path(), &env2);

    let doc = discovery(&host);
    assert!(
        !languages(&doc).iter().any(|l| l == tier.media),
        "a mismatched pin withdraws {} from discovery; acceptedSourceLanguages: {:?}",
        tier.media,
        languages(&doc)
    );
    assert_eq!(
        deploy_source(&host, "pin:fresh", "action", tier.media, "", tier.new_src),
        415,
        "a new deploy of the withdrawn tier is refused 415"
    );
    assert_eq!(
        deploy_source(&host, "pin:old", "action", tier.media, "", tier.new_src),
        415,
        "a redeploy over an existing route is a new deploy, so it is refused too"
    );
    let (code, body) = invoke_post(&host, "pin:old", "x");
    assert_eq!(
        (code, body.as_str()),
        (200, "old:x"),
        "a verb already deployed keeps the runner it was deployed with (isolation={isolation:?}); stderr:\n{}",
        host.stderr_text()
    );
}

fn js_pin_mismatch_withdraws_the_tier_in_process() {
    let runner = require_runner!(js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript");
    pin_mismatch_withdraws_the_tier(&JS, runner, None);
}

fn js_pin_mismatch_withdraws_the_tier_under_process_isolation() {
    let runner = require_runner!(js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript");
    pin_mismatch_withdraws_the_tier(&JS, runner, Some("process"));
}

fn py_pin_mismatch_withdraws_the_tier_in_process() {
    let runner = require_runner!(py_runner_path, "RESTACT_REQUIRE_PY", "Python");
    pin_mismatch_withdraws_the_tier(&PY, runner, None);
}

fn py_pin_mismatch_withdraws_the_tier_under_process_isolation() {
    let runner = require_runner!(py_runner_path, "RESTACT_REQUIRE_PY", "Python");
    pin_mismatch_withdraws_the_tier(&PY, runner, Some("process"));
}

/// Control: a MATCHING pin keeps the tier, and a withdrawn Python tier does not take JS with it.
fn a_matching_pin_keeps_the_tier_and_withdrawal_is_per_tier() {
    let js = require_runner!(js_runner_path, "RESTACT_REQUIRE_JS", "JavaScript");
    let py = require_runner!(py_runner_path, "RESTACT_REQUIRE_PY", "Python");
    let (js_s, py_s) = (js.to_string_lossy().into_owned(), py.to_string_lossy().into_owned());
    let good = sha256_of(&js);
    let wrong = "0".repeat(64);

    let host = HostProc::start(&[
        ("RESTACT_JS_RUNNER_WASM", js_s.as_str()),
        ("RESTACT_JS_RUNNER_SHA", good.as_str()),
        ("RESTACT_PY_RUNNER_WASM", py_s.as_str()),
        ("RESTACT_PY_RUNNER_SHA", wrong.as_str()),
    ]);
    let langs = languages(&discovery(&host));
    assert!(langs.iter().any(|l| l == "text/javascript"), "a matching pin keeps JS: {langs:?}");
    assert!(!langs.iter().any(|l| l == "text/x-python"), "the mismatched Python pin withdraws only Python: {langs:?}");
    assert_eq!(deploy_source(&host, "ctl:js", "action", JS.media, "", JS.new_src), 201);
    assert_eq!(deploy_source(&host, "ctl:py", "action", PY.media, "", PY.new_src), 415);
}

#[test]
fn oss2_discovery_truthfulness_batch_01() {
    batch!(
        object_binding_token_is_absent_under_implicit_and_present_under_strict,
        discovery_never_reports_auto_create_for_any_setting,
        object_binding_token_is_absent_on_an_unconfigured_open_host,
    );
}

#[test]
fn oss2_discovery_truthfulness_batch_02() {
    batch!(
        disable_events_is_parsed_one_way_and_discovery_follows_it,
        disable_events_off_values_leave_eventing_advertised,
        targeted_invalidation_is_truthful_in_process,
    );
}

#[test]
fn oss2_discovery_truthfulness_batch_03() {
    batch!(
        targeted_invalidation_is_truthful_under_process_isolation,
        js_pin_mismatch_withdraws_the_tier_in_process,
        js_pin_mismatch_withdraws_the_tier_under_process_isolation,
    );
}

#[test]
fn oss2_discovery_truthfulness_batch_04() {
    batch!(
        py_pin_mismatch_withdraws_the_tier_in_process,
        py_pin_mismatch_withdraws_the_tier_under_process_isolation,
        a_matching_pin_keeps_the_tier_and_withdrawal_is_per_tier,
    );
}
