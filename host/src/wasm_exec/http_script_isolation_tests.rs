//! Script HTTP verbs under `RESTACT_ISOLATION=process` (ADR-0161 D10, D13, D16): a JavaScript or Python verb
//! deployed `http=true` runs its `handle` in the worker, and the parent serves what the worker assembled.
//!
//! Each cell runs one source on both backends over one filesystem store (the worker is the built `restactd`),
//! so the in-process answer is the control for the isolated one. A worker whose loaded `DeployedVerb` lost
//! `http` runs the script's `invoke` instead of `handle` and answers a plain 200, which every cell notices.
//! The cells test the isolation carry only; what a `handle` return means to the runner (key rules, the
//! undefined member, shadowed globals) is pinned by the runners' own cells.
//!
//! A runner that is not built fails the cell under `RESTACT_REQUIRE_JS=1` / `RESTACT_REQUIRE_PY=1` and is
//! reported as a skip otherwise.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::executors::Executor;
use crate::http_verb::frame::HttpOutcome;
use crate::http_verb::frame_tests::entry;
use crate::http_verb::{HttpDecl, Redirects};
use crate::store::{FsStore, Store};
use crate::tests::require_artifact::{missing, Artifact};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy, PartialEq, Debug)]
enum Be {
    InProc,
    Proc,
}

struct Tier {
    name: &'static str,
    media: &'static str,
    artifact: Artifact,
    runner_rel: &'static str,
    /// Sources: setters, bad return, caught refused setter, returned status after a setter,
    /// undefined/None status after a setter, and a verb with both `invoke` and `handle`.
    setters: &'static str,
    bad_return: &'static str,
    caught_refusal: &'static str,
    returned_replaces: &'static str,
    undefined_keeps: &'static str,
    both: &'static str,
}

const JS: Tier = Tier {
    name: "javascript",
    media: "text/javascript",
    artifact: Artifact::Js,
    runner_rel: "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm",
    setters: "function handle(i){ response.setStatus(201); response.setHeader('Content-Language', 'en'); return {body: 'made'}; }",
    bad_return: "function handle(i){ return {statusCode: 201}; }",
    caught_refusal: "function handle(i){ try { response.setStatus(401); } catch (e) {} return {body: 'carried on'}; }",
    returned_replaces: "function handle(i){ response.setStatus(202); return {status: 201}; }",
    undefined_keeps: "function handle(i){ response.setStatus(202); return {status: undefined}; }",
    both: "function invoke(i){ return 'invoke-ran'; }\nfunction handle(i){ return {body: 'handle-ran'}; }",
};

const PY: Tier = Tier {
    name: "python",
    media: "text/x-python",
    artifact: Artifact::Py,
    runner_rel: "../examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm",
    setters: "def handle(i):\n    response.set_status(201)\n    response.set_header('Content-Language', 'en')\n    return {'body': 'made'}\n",
    bad_return: "def handle(i):\n    return {'status_code': 201}\n",
    caught_refusal: "def handle(i):\n    try:\n        response.set_status(401)\n    except Exception:\n        pass\n    return {'body': 'carried on'}\n",
    returned_replaces: "def handle(i):\n    response.set_status(202)\n    return {'status': 201}\n",
    undefined_keeps: "def handle(i):\n    response.set_status(202)\n    return {'status': None}\n",
    both: "def invoke(i):\n    return 'invoke-ran'\ndef handle(i):\n    return {'body': 'handle-ran'}\n",
};

/// What a caller sees: the outcome's parts, or the problem the edge would serve.
type Answer = Result<(u16, Vec<(String, String)>, Option<String>, String), (u16, String, String)>;

fn who() -> Principal {
    Principal { subject: Some("alice".into()), ..Default::default() }
}

fn answer(r: Result<HttpOutcome, InvokeError>) -> Answer {
    match r {
        Ok(o) => {
            let mut h = o.headers.clone();
            h.sort();
            Ok((o.status, h, o.content_type.clone(), String::from_utf8_lossy(&o.body).into_owned()))
        }
        Err(e) => {
            let (s, c, d, _) = super::http_isolation_tests::served(e);
            Err((s, c, d))
        }
    }
}

/// Deploy `src` as an HTTP action on `be` and invoke it once. `None` when the runner is not built.
fn run(t: &Tier, be: Be, src: &str) -> Option<Answer> {
    let runner = match std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(t.runner_rel)) {
        Ok(b) => b,
        Err(_) => {
            missing(t.artifact, &format!("the {} runner", t.name));
            return None;
        }
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn Store> = Arc::new(FsStore::open(dir.path()).expect("store"));
    store.page_token_key(&[7u8; 32]).expect("page-token key");
    let inner = WasmtimeExecutor::new(store).expect("executor");
    inner.register_script_runtime(t.media, &runner).expect("register the runner");
    let exec: Arc<dyn Executor> = match be {
        Be::InProc => Arc::new(inner),
        Be::Proc => {
            let mut pe = crate::process_exec::ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).expect("process executor");
            pe.set_exe(crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary"));
            Arc::new(pe)
        }
    };
    exec.set_advertised_features(Arc::new(std::collections::BTreeSet::from([crate::http_verb::TOKEN_HANDLERS.to_string()])));
    let route = format!("scr{}:run", NEXT.fetch_add(1, Ordering::SeqCst));
    let opts = DeployOptions {
        http: Some(HttpDecl { request_headers: Vec::new(), produces: Vec::new(), redirects: Redirects::None }),
        kind: VerbKind::Action,
        limits: Limits { wall_clock_ms: 30_000, ..Limits::default() },
        allowed_calls: Default::default(),
        source_media_type: t.media.to_string(),
        policy: Policy::default_for("alice"),
        grant_compose: false,
        grant_data: false,
        grant_event: false,
        grant_llm: false,
        produces: None,
        runs_as_owner: false,
        invoker_grant: false,
        paused: false,
        deployed_by: None,
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        stamp: Default::default(),
    };
    exec.deploy_source(&route, src.as_bytes(), opts).unwrap_or_else(|e| panic!("[{}/{be:?}] deploy: {e:?}", t.name));
    Some(answer(exec.invoke_http(&route, Some(VerbKind::Action), &who(), Vec::new(), entry("POST"))))
}

/// Both backends' answers for `src`; the in-process one is returned first. `None` when the runner is missing.
fn both(t: &Tier, src: &str) -> Option<(Answer, Answer)> {
    let a = run(t, Be::InProc, src)?;
    let p = run(t, Be::Proc, src)?;
    Some((a, p))
}

/// A `handle` that sets a status and a header is answered with both on either backend.
/// Kills: a worker whose `DeployedVerb` lost `http` (the script runs `invoke`, so no status, header or body).
fn status_and_header(t: &Tier) {
    let Some((a, p)) = both(t, t.setters) else { return };
    let want: Answer = Ok((201, vec![("content-language".into(), "en".into())], None, "made".into()));
    assert_eq!(a, want, "[{}/in-process] the control", t.name);
    assert_eq!(p, want, "[{}/process] the worker's status, header and body", t.name);
}

/// A verb with both `invoke` and `handle` runs `handle` under isolation, as in process.
/// Kills: a worker that loses `http` and so runs `invoke`.
fn handle_beats_invoke(t: &Tier) {
    let Some((a, p)) = both(t, t.both) else { return };
    assert_eq!(a.as_ref().map(|o| o.3.as_str()), Ok("handle-ran"), "[{}/in-process] the control", t.name);
    assert_eq!(p.as_ref().map(|o| o.3.as_str()), Ok("handle-ran"), "[{}/process]", t.name);
}

/// A bad `handle` return and a caught refused setter are each `500 invalid-verb-response`, with the same
/// detail from the worker as in process.
fn the_same_500(t: &Tier) {
    for (what, src) in [("a bad return", t.bad_return), ("a caught refusal", t.caught_refusal)] {
        let Some((a, p)) = both(t, src) else { return };
        let (s, c, _) = a.as_ref().expect_err(&format!("[{}] {what}: the control must be refused", t.name)).clone();
        assert_eq!((s, c.as_str()), (500, "invalid-verb-response"), "[{}/in-process] {what}", t.name);
        assert_eq!(p, a, "[{}] {what}: the worker's answer is the in-process one", t.name);
    }
}

/// A returned status replaces an earlier setter's; an undefined/None status leaves it.
fn replace_and_keep(t: &Tier) {
    for (what, src, want) in [("replaces", t.returned_replaces, 201), ("undefined keeps", t.undefined_keeps, 202)] {
        let Some((a, p)) = both(t, src) else { return };
        assert_eq!(a.as_ref().map(|o| o.0), Ok(want), "[{}/in-process] {what}: the control", t.name);
        assert_eq!(p.as_ref().map(|o| o.0), Ok(want), "[{}/process] {what}", t.name);
    }
}

// Python cells run today. The JavaScript runner on this branch has no `handle` entry yet (T12, branch
// feat/975-t12), so its cells are ignored until that merges; un-ignore them with it.
#[test]
fn a_py_handle_sets_a_status_and_a_header_under_isolation() {
    status_and_header(&PY);
}
#[test]
fn a_py_http_verb_with_both_runs_handle_under_isolation() {
    handle_beats_invoke(&PY);
}
#[test]
fn a_py_bad_return_and_a_caught_refusal_are_the_same_500_under_isolation() {
    the_same_500(&PY);
}
#[test]
fn a_py_returned_status_replaces_and_a_none_one_keeps_the_setters_under_isolation() {
    replace_and_keep(&PY);
}

#[test]
#[ignore = "needs the JavaScript runner's `handle` entry (T12, feat/975-t12)"]
fn a_js_handle_sets_a_status_and_a_header_under_isolation() {
    status_and_header(&JS);
}
#[test]
#[ignore = "needs the JavaScript runner's `handle` entry (T12, feat/975-t12)"]
fn a_js_http_verb_with_both_runs_handle_under_isolation() {
    handle_beats_invoke(&JS);
}
#[test]
#[ignore = "needs the JavaScript runner's `handle` entry (T12, feat/975-t12)"]
fn a_js_bad_return_and_a_caught_refusal_are_the_same_500_under_isolation() {
    the_same_500(&JS);
}
#[test]
#[ignore = "needs the JavaScript runner's `handle` entry (T12, feat/975-t12)"]
fn a_js_returned_status_replaces_and_an_undefined_one_keeps_the_setters_under_isolation() {
    replace_and_keep(&JS);
}
