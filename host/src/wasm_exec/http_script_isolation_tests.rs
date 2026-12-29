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
    /// A plain verb's `invoke` that makes one call: `@@` is replaced with the call expression.
    plain: &'static str,
    /// The same, with the call inside the language's own catch.
    plain_caught: &'static str,
    /// The call expressions: the method, a header read and each setter.
    calls: [&'static str; 5],
    /// A plain verb that writes `disc/<n>` and then calls `request.method()`; `@P` is the path.
    write_then_call: &'static str,
    /// The same write without the call.
    write_only: &'static str,
    /// A plain verb answering what `disc/<n>` holds, `none` when it is absent.
    read: &'static str,
    /// A plain verb that never touches either global.
    untouched: &'static str,
    /// A plain verb that writes `disc/m`, composes `@K` inside the language's catch, and answers `caught` or `ran`.
    catching_caller: &'static str,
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
    plain: "function invoke(i){ @@; return 'ran'; }",
    plain_caught: "function invoke(i){ try { @@; } catch (e) { return 'caught'; } return 'ran'; }",
    calls: ["request.method()", "request.header('x-a')", "response.setStatus(201)", "response.setHeader('Content-Language', 'en')", "response.setContentType('text/plain')"],
    write_then_call: "function invoke(i){ obj.setAt('@P', 'k', 'v'); request.method(); return 'ran'; }",
    write_only: "function invoke(i){ obj.setAt('@P', 'k', 'v'); return 'ran'; }",
    read: "function invoke(i){ try { var v = obj.getAt('@P', 'k'); return v === undefined || v === null ? 'none' : String(v); } catch (e) { return 'none'; } }",
    untouched: "function invoke(i){ return 'ran'; }",
    catching_caller: "function invoke(i){ obj.setAt('disc/m', 'k', '1'); try { compose('@K', ''); } catch (e) { return 'caught'; } return 'ran'; }",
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
    plain: "def invoke(i):\n    @@\n    return 'ran'\n",
    plain_caught: "def invoke(i):\n    try:\n        @@\n    except Exception:\n        return 'caught'\n    return 'ran'\n",
    calls: ["request.method()", "request.header('x-a')", "response.set_status(201)", "response.set_header('Content-Language', 'en')", "response.set_content_type('text/plain')"],
    write_then_call: "def invoke(i):\n    obj.set_at('@P', 'k', 'v')\n    request.method()\n    return 'ran'\n",
    write_only: "def invoke(i):\n    obj.set_at('@P', 'k', 'v')\n    return 'ran'\n",
    read: "def invoke(i):\n    try:\n        v = obj.get_at('@P', 'k')\n        return 'none' if v is None else str(v)\n    except Exception:\n        return 'none'\n",
    untouched: "def invoke(i):\n    return 'ran'\n",
    catching_caller: "def invoke(i):\n    obj.set_at('disc/m', 'k', '1')\n    try:\n        compose('@K', '')\n    except Exception:\n        return 'caught'\n    return 'ran'\n",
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

/// An executor for `t` on `be` over a fresh filesystem store; `None` when the runner is not built. `atomic`
/// is the consistency level, which the worker inherits.
fn rig(t: &Tier, be: Be, atomic: bool) -> Option<(Arc<dyn Executor>, tempfile::TempDir)> {
    let runner = match std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(t.runner_rel)) {
        Ok(b) => b,
        Err(_) => {
            missing(t.artifact, &format!("the {} runner", t.name));
            return None;
        }
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn Store> = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).expect("store"));
    store.page_token_key(&[7u8; 32]).expect("page-token key");
    let mut inner = WasmtimeExecutor::new(store).expect("executor");
    inner.set_atomic_invocation(atomic);
    inner.register_script_runtime(t.media, &runner).expect("register the runner");
    let exec: Arc<dyn Executor> = match be {
        Be::InProc => Arc::new(inner),
        Be::Proc => {
            let mut pe =
                crate::process_exec::ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string()))
                    .expect("process executor");
            pe.set_confinement(None);
            pe.with_test_compile_child();
            pe.set_exe(crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary"));
            Arc::new(pe)
        }
    };
    exec.set_advertised_features(Arc::new(std::collections::BTreeSet::from([
        crate::http_verb::TOKEN_HANDLERS.to_string()
    ])));
    Some((exec, dir))
}

/// Deploy `src` as an action on `exec`: an HTTP verb when `http`, a plain one otherwise. `data` grants `object`.
fn deploy(exec: &Arc<dyn Executor>, t: &Tier, be: Be, src: &str, http: bool, data: bool) -> String {
    deploy_calling(exec, t, be, src, http, data, &[])
}

/// As [`deploy`], granting `compose` with `calls` declared as the verb's edges.
fn deploy_calling(
    exec: &Arc<dyn Executor>,
    t: &Tier,
    be: Be,
    src: &str,
    http: bool,
    data: bool,
    calls: &[&str],
) -> String {
    let route = format!("scr{}:run", NEXT.fetch_add(1, Ordering::SeqCst));
    let opts = DeployOptions {
        http: http.then(|| HttpDecl {
            request_query: Vec::new(),
            request_query_any: false,
            request_headers: Vec::new(),
            produces: Vec::new(),
            redirects: Redirects::None,
            verify: None,
        }),
        kind: VerbKind::Action,
        limits: Limits { wall_clock_ms: 30_000, ..Limits::default() },
        allowed_calls: calls.iter().map(|c| c.to_string()).collect(),
        source_media_type: t.media.to_string(),
        policy: Policy::default_for("alice"),
        grant_compose: !calls.is_empty(),
        grant_data: data,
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
    route
}

/// Deploy `src` as an HTTP action on `be` and invoke it once. `None` when the runner is not built.
fn run(t: &Tier, be: Be, src: &str) -> Option<Answer> {
    let (exec, _dir) = rig(t, be, false)?;
    let route = deploy(&exec, t, be, src, true, false);
    Some(answer(exec.invoke_http(&route, Some(VerbKind::Action), &who(), Vec::new(), entry("POST"))))
}

/// Invoke a deployed plain verb once, as the edge would answer it: the output text, or the problem.
fn call_plain(exec: &Arc<dyn Executor>, route: &str) -> Result<String, (u16, String, String)> {
    match exec.invoke(route, Some(VerbKind::Action), &who(), Vec::new()) {
        Ok(b) => Ok(String::from_utf8_lossy(&b).into_owned()),
        Err(e) => {
            let (s, c, d, _) = super::http_isolation_tests::served(e);
            Err((s, c, d))
        }
    }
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

// Each pair of cells needs its built runner to expose the `handle` entry; a missing runner skips, or
// fails under RESTACT_REQUIRE_JS / RESTACT_REQUIRE_PY.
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
fn a_js_handle_sets_a_status_and_a_header_under_isolation() {
    status_and_header(&JS);
}
#[test]
fn a_js_http_verb_with_both_runs_handle_under_isolation() {
    handle_beats_invoke(&JS);
}
#[test]
fn a_js_bad_return_and_a_caught_refusal_are_the_same_500_under_isolation() {
    the_same_500(&JS);
}
#[test]
fn a_js_returned_status_replaces_and_an_undefined_one_keeps_the_setters_under_isolation() {
    replace_and_keep(&JS);
}

// ---- a script verb that is not an HTTP verb holds neither global ----

/// Both backends, the same problem each: any call of either global in a plain verb ends the invocation as `500 trap`.
fn plain_trap(t: &Tier, route_src: &str) {
    for be in [Be::InProc, Be::Proc] {
        let Some((exec, _dir)) = rig(t, be, false) else { return };
        let route = deploy(&exec, t, be, route_src, false, false);
        let r = exec.invoke(&route, Some(VerbKind::Action), &who(), Vec::new());
        let e = r.expect_err(&format!("[{}/{be:?}] the call must end the invocation", t.name));
        let d = match &e {
            crate::wasm_exec::InvokeError::VerbFailed(f) => f.snapshot()["message"].as_str().unwrap_or("").to_string(),
            other => panic!("[{}/{be:?}] not a failed verb: {other:?}", t.name),
        };
        let (s, c, _, _) = super::http_isolation_tests::served(e);
        assert_eq!((s, c.as_str()), (500, "trap"), "[{}/{be:?}] {route_src}: {d}", t.name);
        // The message names the call as the verb's language spells it, and the declaration it needs.
        let spelled = t
            .calls
            .iter()
            .map(|c| c.split('(').next().unwrap_or(c))
            .find(|n| route_src.contains(n))
            .expect("a known call");
        assert!(
            d.contains(spelled) && d.contains("http=true") && !d.contains("backtrace"),
            "[{}/{be:?}] {spelled}: {d}",
            t.name
        );
    }
}

/// `method()`, `header(name)` and each setter in a plain verb are `500 trap`, caught or not, on both backends.
/// Kills: a plain frame that still answers the synthetic request or refuses with `invalid-verb-response`.
fn every_call_traps_in_a_plain_verb(t: &Tier) {
    for call in t.calls {
        plain_trap(t, &t.plain.replace("@@", call));
        plain_trap(t, &t.plain_caught.replace("@@", call));
    }
}

/// A trap discards the frame's writes; the control (no global call) commits them, so the cell sees the write path work.
/// Kills: a trap that leaves an earlier `object.set-at` committed.
fn a_trap_discards_the_frames_writes(t: &Tier) {
    for be in [Be::InProc, Be::Proc] {
        let Some((exec, _dir)) = rig(t, be, true) else { return };
        let reader = deploy(&exec, t, be, &t.read.replace("@P", "disc/r"), false, true);
        let trapper = deploy(&exec, t, be, &t.write_then_call.replace("@P", "disc/r"), false, true);
        let (s, c, _) = call_plain(&exec, &trapper).expect_err("the verb traps");
        assert_eq!((s, c.as_str()), (500, "trap"), "[{}/{be:?}]", t.name);
        assert_eq!(
            call_plain(&exec, &reader).as_deref(),
            Ok("none"),
            "[{}/{be:?}] the trapped frame's write is discarded",
            t.name
        );

        let writer = deploy(&exec, t, be, &t.write_only.replace("@P", "disc/w"), false, true);
        assert_eq!(
            call_plain(&exec, &writer).as_deref(),
            Ok("ran"),
            "[{}/{be:?}] control: the same write without the call commits",
            t.name
        );
        let wreader = deploy(&exec, t, be, &t.read.replace("@P", "disc/w"), false, true);
        assert_eq!(
            call_plain(&exec, &wreader).as_deref(),
            Ok("v"),
            "[{}/{be:?}] control: the write is readable",
            t.name
        );
    }
}

/// A callee's trap discards the callee's writes and not the caller's, on both backends. The control child makes the
/// same write without the call, so the discard is the trap's and not an absent write.
/// Kills: a trap that reaches past its own frame, or one that no longer discards it.
fn a_callees_trap_keeps_the_callers_writes(t: &Tier) {
    for be in [Be::InProc, Be::Proc] {
        let Some((exec, _dir)) = rig(t, be, true) else { return };
        let reader_m = deploy(&exec, t, be, &t.read.replace("@P", "disc/m"), false, true);
        let reader_c = deploy(&exec, t, be, &t.read.replace("@P", "disc/c"), false, true);
        for (label, child_src, want_c) in [
            ("trapping callee", t.write_then_call.replace("@P", "disc/c"), "none"),
            ("control callee", t.write_only.replace("@P", "disc/c"), "v"),
        ] {
            let kid = deploy(&exec, t, be, &child_src, false, true);
            let caller = deploy_calling(&exec, t, be, &t.catching_caller.replace("@K", &kid), false, true, &[&kid]);
            let want_answer = if want_c == "none" { "caught" } else { "ran" };
            assert_eq!(
                call_plain(&exec, &caller).as_deref(),
                Ok(want_answer),
                "[{}/{be:?}] {label}: the caller's answer",
                t.name
            );
            assert_eq!(
                call_plain(&exec, &reader_m).as_deref(),
                Ok("1"),
                "[{}/{be:?}] {label}: the caller's write survives",
                t.name
            );
            assert_eq!(
                call_plain(&exec, &reader_c).as_deref(),
                Ok(want_c),
                "[{}/{be:?}] {label}: the callee's write",
                t.name
            );
        }
    }
}

#[test]
fn a_py_callees_trap_keeps_the_callers_writes_under_isolation() {
    a_callees_trap_keeps_the_callers_writes(&PY);
}
#[test]
fn a_js_callees_trap_keeps_the_callers_writes_under_isolation() {
    a_callees_trap_keeps_the_callers_writes(&JS);
}

/// Controls: a plain verb that never touches the globals answers 200, and an `http=true` verb's `method()` and
/// setters still work, on both backends.
fn plain_without_calls_and_http_with_calls_still_work(t: &Tier) {
    for be in [Be::InProc, Be::Proc] {
        let Some((exec, _dir)) = rig(t, be, false) else { return };
        let route = deploy(&exec, t, be, t.untouched, false, false);
        assert_eq!(
            call_plain(&exec, &route).as_deref(),
            Ok("ran"),
            "[{}/{be:?}] a plain verb that touches no global",
            t.name
        );
    }
    let src = if t.media == "text/javascript" {
        "function handle(i){ response.setStatus(201); return {body: request.method()}; }"
    } else {
        "def handle(i):\n    response.set_status(201)\n    return {'body': request.method()}\n"
    };
    let Some((a, p)) = both(t, src) else { return };
    let want: Answer = Ok((201, Vec::new(), None, "POST".into()));
    assert_eq!(a, want, "[{}/in-process] an http=true verb keeps both globals", t.name);
    assert_eq!(p, want, "[{}/process]", t.name);
}

#[test]
fn a_py_plain_verbs_global_calls_trap_on_both_backends() {
    every_call_traps_in_a_plain_verb(&PY);
}
#[test]
fn a_js_plain_verbs_global_calls_trap_on_both_backends() {
    every_call_traps_in_a_plain_verb(&JS);
}
#[test]
fn a_py_trap_in_a_plain_verb_discards_its_writes() {
    a_trap_discards_the_frames_writes(&PY);
}
#[test]
fn a_js_trap_in_a_plain_verb_discards_its_writes() {
    a_trap_discards_the_frames_writes(&JS);
}
#[test]
fn py_controls_a_plain_verb_without_calls_and_an_http_verb_with_them() {
    plain_without_calls_and_http_with_calls_still_work(&PY);
}
#[test]
fn js_controls_a_plain_verb_without_calls_and_an_http_verb_with_them() {
    plain_without_calls_and_http_with_calls_still_work(&JS);
}
