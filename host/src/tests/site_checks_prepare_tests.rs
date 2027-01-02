//! Preparations (ADR-0221 D6, D7, D9): the input a guest gets, the order they run in, which targets they take, how
//! they fail, the time they use and what becomes of an error on a prepared route.
//!
//! cargo test -p restactd --lib site_checks_prepare
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::{json, Value};
use tracing_subscriber::layer::SubscriberExt;

use crate::site_checks::{Preparation, PrepareCall, Scope, SiteKind};
use crate::store::{MemStore, Store};
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::failure_detail_tests::{js_runner, trapping_wasm};
use crate::tests::grants_tests::{token, Resp};
use crate::tests::http_verb_py_tests::py_runner;
use crate::tests::sec_principal_tests::stock;
use crate::tests::site_checks_support::*;
use crate::wasm_exec::{InvokeError, NativeCtx, NativeHandler, VerbKind};
use crate::{HostBuilder, InvocationError};

const WORD: &str = "kumquat";
const PLAN: &str = "club:plan";
const RAISED: &str = "the verb raised an error";
/// Wide enough for a script to start on a loaded machine; a hook that is late sleeps past it.
const WALL_MS: u64 = 5_000;
const PAST_WALL: Duration = Duration::from_millis(WALL_MS + 500);

fn named(code: &str) -> String {
    format!("the verb returned `{code}`, a code only the server attests")
}

fn accept_all() -> Option<Preparation> {
    Some(Preparation::accept(|_| true))
}

/// A registration at [`PLAN`] whose preparation is whatever `make` returns.
fn planned(make: impl Fn() -> Option<Preparation> + Send + Sync + 'static) -> HostBuilder {
    HostBuilder::new().register_site_prepare(PLAN, REV, move |_: &mut PrepareCall<'_>| make())
}

/// The guest's input, in brackets (see [`JS_ECHO`]). `wat` returns it without running the witness.
fn echo_component() -> Vec<u8> {
    trapping_wasm(
        "echo",
        "(i32.store8 (i32.const 4096) (i32.const 91))
         (memory.copy (i32.const 4097) (local.get 0) (local.get 1))
         (i32.store8 (i32.add (i32.const 4097) (local.get 1)) (i32.const 93))
         (i32.store (i32.const 2048) (i32.const 0))
         (i32.store (i32.const 2052) (i32.const 4096))
         (i32.store (i32.const 2056) (i32.add (local.get 1) (i32.const 2)))
         (i32.const 2048)",
    )
}

/// `len` zero bytes, which are not JSON.
fn zeros_component(len: usize) -> Vec<u8> {
    trapping_wasm(
        "zeros",
        &format!(
            "(drop (memory.grow (i32.const 200)))
             (i32.store (i32.const 2048) (i32.const 0))
             (i32.store (i32.const 2052) (i32.const 65536))
             (i32.store (i32.const 2056) (i32.const {len}))
             (i32.const 2048)"
        ),
    )
}

async fn component(site: &Site, route: &str, extra: &str, bytes: Vec<u8>) {
    upload(site, route, "application/wasm", extra, bytes).await;
}

const JSON_FUNCTION: &str = "kind=function&produces=application%2Fjson";

fn text(r: Result<Vec<u8>, InvokeError>, row: &str) -> String {
    String::from_utf8(r.unwrap_or_else(|e| panic!("{row}: {e:?}"))).expect("UTF-8")
}

// ---- input ---------------------------------------------------------------

#[tokio::test]
async fn the_guest_gets_the_callers_bytes_null_or_the_new_value() {
    let tiers = [("component", true), ("javascript", js_runner().is_some()), ("python", py_runner().is_some())];
    let mine = r#" { "want" : 2 } "#;
    let cells: [(&str, Option<Value>, &str, &str); 5] = [
        ("the caller's bytes", None, mine, mine),
        ("no input", None, "", ""),
        ("null", Some(Value::Null), mine, "null"),
        // One member an object, so that no member order is asserted.
        ("an array", Some(json!([1, "two", {"three": null}])), mine, r#"[1,"two",{"three":null}]"#),
        ("a string", Some(json!("a\"b")), "", r#""a\"b""#),
    ];
    for (tier, built) in tiers {
        if !built {
            continue;
        }
        let ran = Witness::default();
        let new = Arc::new(Mutex::new(None::<Value>));
        let seen = Arc::new(Mutex::new(None));
        let (next, saw) = (new.clone(), seen.clone());
        let b = HostBuilder::new().register_site_prepare(PLAN, REV, move |c: &mut PrepareCall<'_>| {
            *saw.lock().unwrap() =
                Some((c.route().to_string(), c.caller().subject.clone(), c.deadline() > Instant::now()));
            let made = Preparation::accept(|_| true);
            Some(match next.lock().unwrap().clone() {
                Some(v) => made.input(v),
                None => made,
            })
        });
        let site = host(ran.on(b));
        match tier {
            "component" => component(&site, PLAN, JSON_FUNCTION, echo_component()).await,
            "javascript" => js(&site, PLAN, ECHOES, JS_ECHO).await,
            _ => upload(&site, PLAN, "text/x-python", ECHOES, PY_ECHO.as_bytes().to_vec()).await,
        }
        for (label, replacement, sent, got) in &cells {
            let row = format!("{tier}, {label}");
            *new.lock().unwrap() = replacement.clone();
            *seen.lock().unwrap() = None;
            assert_eq!(text(invoke(&site, PLAN, sent), &row), format!("[{got}]"), "{row}");
            assert_eq!(*seen.lock().unwrap(), Some((PLAN.to_string(), Some("alice".to_string()), true)), "{row}");
        }
    }
}

/// What the guest answers is judged against the facts the preparation kept, which the guest never holds.
#[tokio::test]
async fn the_predicate_judges_the_answer_against_the_saved_facts() {
    if js_runner().is_none() {
        return;
    }
    let ran = Witness::default();
    let b = planned(|| {
        let allowed = json!(["ada", "bel"]);
        let given = allowed.clone();
        Some(Preparation::accept(move |a| a.value() == &json!([allowed])).input(given))
    });
    let site = host(ran.on(b));
    js(&site, PLAN, ECHOES, JS_ECHO).await;
    let r = get(&site, PLAN).await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, r#"[["ada","bel"]]"#));
    let grows = r#"function invoke(i){ compose("zz:ran"); const l = JSON.parse(i); l.push("kumquat");
        return JSON.stringify([l]); }"#;
    js(&site, "club/below:plan", ECHOES, grows).await;
    let r = get(&site, "club/below:plan").await;
    assert_refused(&r);
    assert_absent(&r, WORD);
    assert_eq!(ran.ran(), 2);
}

// ---- several preparations --------------------------------------------------

#[derive(Clone, Default)]
struct Made {
    input: Option<&'static str>,
    max_bytes: Option<usize>,
    refuse: bool,
    reject: bool,
}

type Order = Arc<Mutex<Vec<String>>>;

fn recording(b: HostBuilder, route: &str, name: &'static str, order: &Order, made: Made) -> HostBuilder {
    let order = order.clone();
    b.register_site_prepare(route, REV, move |_: &mut PrepareCall<'_>| {
        order.lock().unwrap().push(format!("prepare {name}"));
        if made.refuse {
            return None;
        }
        let (order, reject) = (order.clone(), made.reject);
        let mut p = Preparation::accept(move |_| {
            order.lock().unwrap().push(name.to_string());
            !reject
        });
        if let Some(input) = made.input {
            p = p.input(json!(input));
        }
        if let Some(n) = made.max_bytes {
            p = p.max_bytes(n);
        }
        Some(p)
    })
}

#[tokio::test]
async fn the_closest_input_and_the_smallest_limit_win_and_the_deepest_runs_first() {
    if js_runner().is_none() {
        return;
    }
    let deep = "club/rules:plan";
    let made = |input, max_bytes| Made { input, max_bytes, ..Made::default() };
    let both: &[&str] = &["prepare closer", "prepare outer", "closer", "outer"];
    let plain = Made::default;
    let refuse = Made { refuse: true, ..Made::default() };
    let reject = Made { reject: true, ..Made::default() };
    // `[1234]`, the caller's own input echoed, is 6 bytes.
    // The row, the outer and the closer preparation, the answer if there is one, and who was asked.
    type Cell<'a> = (&'a str, Made, Made, Option<&'a str>, &'a [&'a str]);
    let cells: Vec<Cell<'_>> = vec![
        ("both run", plain(), plain(), Some("[1234]"), both),
        ("the closer's input wins", made(Some("outer"), None), made(Some("closer"), None), Some(r#"["closer"]"#), both),
        ("the outer's input fills in", made(Some("outer"), None), plain(), Some(r#"["outer"]"#), both),
        ("the limit fits", made(None, Some(6)), made(None, Some(7)), Some("[1234]"), both),
        ("the outer's smaller limit", made(None, Some(5)), made(None, Some(6)), None, &both[..2]),
        ("the closer's smaller limit", made(None, Some(6)), made(None, Some(5)), None, &both[..2]),
        ("the closer's predicate refuses", plain(), reject.clone(), None, &both[..3]),
        ("the outer's predicate refuses", reject, plain(), None, both),
        ("the closer returns None", plain(), refuse, None, &both[..1]),
    ];
    for (row, outer, closer, answer, want) in cells {
        let (ran, order) = (Witness::default(), Order::default());
        let b = recording(HostBuilder::new(), "club:plan", "outer", &order, outer);
        let b = recording(b, deep, "closer", &order, closer);
        let site = host(ran.on(b));
        js(&site, deep, ECHOES, JS_ECHO).await;
        let r = invoke(&site, deep, "1234");
        match answer {
            Some(answer) => assert_eq!(text(r, row), answer, "{row}"),
            None => assert!(
                matches!(&r, Err(InvokeError::Refused { code, detail }) if code == "result-refused" && detail == REFUSED),
                "{row}: {r:?}"
            ),
        }
        assert_eq!(*order.lock().unwrap(), want, "{row}");
    }
}

#[tokio::test]
async fn a_predicate_takes_its_preparations_place_among_the_checks() {
    if js_runner().is_none() {
        return;
    }
    let deep = "club/rules:plan";
    let run = |refuses: &'static str, one_path: bool| async move {
        let order = Order::default();
        let check = |b: HostBuilder, scope: Scope, name: &'static str| {
            let order = order.clone();
            let log = Log::default();
            let hook = log.hook(move |_| {
                order.lock().unwrap().push(name.to_string());
                name != refuses
            });
            b.register_site_check(scope, REV, hook)
        };
        let outer = |b: HostBuilder| {
            recording(b, "club:plan", "predicate", &order, Made { reject: refuses == "predicate", ..Made::default() })
        };
        let b = if one_path {
            let b = check(HostBuilder::new(), Scope::under("club"), "under");
            let b = check(b, Scope::route("club:plan"), "before");
            check(outer(b), Scope::route("club:plan"), "after")
        } else {
            let b = check(HostBuilder::new(), Scope::under("/"), "root");
            check(outer(b), Scope::route(deep), "deep")
        };
        let ran = Witness::default();
        let site = host(ran.on(b));
        js(&site, deep, ECHOES, JS_ECHO).await;
        // The witness is under the root check too, so only what judged the plan counts.
        let ok = invoke(&site, deep, "1").is_ok();
        let mut seen = order.lock().unwrap().clone();
        seen.retain(|n| n != "prepare predicate");
        if !one_path && seen.first().map(String::as_str) == Some("root") {
            seen.remove(0);
        }
        (ok, seen)
    };
    assert_eq!(run("", false).await, (true, vec!["deep".into(), "predicate".into(), "root".into()]));
    assert_eq!(run("deep", false).await, (false, vec!["deep".into()]));
    assert_eq!(run("predicate", false).await, (false, vec!["deep".into(), "predicate".into()]));
    let all = vec!["before".to_string(), "predicate".into(), "after".into(), "under".into()];
    assert_eq!(run("", true).await, (true, all.clone()));
    assert_eq!(run("predicate", true).await, (false, all[..2].to_vec()));
}

#[tokio::test]
async fn a_check_beside_the_preparation_sees_the_answer_and_the_error() {
    if js_runner().is_none() {
        return;
    }
    let (log, ran) = (Log::default(), Witness::default());
    let judged = Arc::new(AtomicUsize::new(0));
    let asked = judged.clone();
    let b = planned(move || {
        let asked = asked.clone();
        Some(Preparation::accept(move |_| {
            asked.fetch_add(1, Ordering::SeqCst);
            true
        }))
    });
    let b = check(b, Scope::route(PLAN), &log, |s| !s.holds(WORD));
    let site = host(ran.on(b));
    js(&site, PLAN, ECHOES, &errors_script()).await;
    let r = get(&site, "club:plan?input=ok").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let s = log.only();
    assert_eq!((s.kind, s.value), (SiteKind::Function, Some(json!([]))));
    assert_refused(&get(&site, "club:plan?input=oops").await);
    let s = log.last();
    assert_eq!((s.kind, s.code.as_deref(), s.message.as_deref()), (SiteKind::Error, Some("oops"), Some(WORD)));
    assert_eq!((log.count(), judged.load(Ordering::SeqCst)), (2, 1), "the predicate never judges an error");
}

// ---- targets ---------------------------------------------------------------

enum Target {
    Script(&'static str),
    Component(&'static str),
    Native(&'static str),
}

#[tokio::test]
async fn an_ineligible_target_is_refused_before_it_runs() {
    if js_runner().is_none() {
        return;
    }
    let handler = r#"function handle(i){ compose("zz:ran"); return {body: "[]"}; }"#;
    let plain = r#"function invoke(i){ compose("zz:ran"); return "[]"; }"#;
    // A component here traps if it runs.
    let cells = [
        ("an action", "GET", Target::Script("kind=action&calls=zz:ran"), plain),
        ("an HTTP verb", "GET", Target::Script("kind=function&calls=zz:ran&http=true&redirects=none"), handler),
        ("owner-running", "GET", Target::Script("kind=function&calls=zz:ran&runs_as=owner"), plain),
        ("text/plain", "GET", Target::Script("kind=function&calls=zz:ran&produces=text%2Fplain"), plain),
        (
            "latin-1",
            "GET",
            Target::Script("kind=function&calls=zz:ran&produces=application%2Fjson%3B%20charset%3Diso-8859-1"),
            plain,
        ),
        ("a component with no type", "GET", Target::Component("kind=function"), ""),
        ("a native", "GET", Target::Native("application/json"), ""),
    ];
    for (row, method, target, src) in cells {
        let (ran, asked) = (Witness::default(), Arc::new(AtomicUsize::new(0)));
        let count = asked.clone();
        let hook = move |_: &mut PrepareCall<'_>| {
            count.fetch_add(1, Ordering::SeqCst);
            accept_all()
        };
        let b = HostBuilder::new().register_site_prepare(PLAN, REV, hook.clone());
        let mut b = ran.on(b.register_site_prepare("open:ok", REV, hook));
        let method = if row == "an action" { "POST" } else { method };
        if let Target::Native(media) = &target {
            let inner: NativeHandler = Arc::new(|ctx: &mut NativeCtx| ctx.compose(WITNESS, Vec::new()));
            let mut s = composing(VerbKind::Function, &[WITNESS]);
            s.produces = Some((*media).to_string());
            b = b.register_native_verb(PLAN, s, inner);
        }
        let site = host(b);
        match target {
            Target::Script(query) => js(&site, PLAN, query, src).await,
            Target::Component(query) => component(&site, PLAN, query, trapping_wasm("no", "unreachable")).await,
            Target::Native(_) => {}
        }
        let r = req(&site, method, "/act/club:plan", &[], (method == "POST").then(|| json!({}))).await;
        assert_refused(&r);
        assert_eq!((asked.load(Ordering::SeqCst), ran.ran()), (0, 0), "{row}: no hook and no guest");
        // A script that declares no type answers JSON, so it is eligible.
        js(&site, "open:ok", ECHOES, JS_ECHO).await;
        let r = get(&site, "open:ok").await;
        assert_eq!(r.status, StatusCode::OK, "{row}: the control: {}", r.text);
        assert_eq!((asked.load(Ordering::SeqCst), ran.ran()), (1, 1), "{row}: the control");
    }
}

#[tokio::test]
async fn a_component_that_declares_json_is_eligible() {
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    let site = host(planned(move || {
        count.fetch_add(1, Ordering::SeqCst);
        accept_all()
    }));
    let query = "kind=function&produces=application%2Fjson%3B%20charset%3DUTF-8";
    component(&site, PLAN, query, echo_component()).await;
    let r = get(&site, PLAN).await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "[]"));
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}

/// Callers receive the type and the predicate never sees it, so a parameter could carry text past the rule.
#[tokio::test]
async fn only_a_plain_utf8_charset_may_follow_the_type() {
    let encoded = |media: &str| media.bytes().map(|b| format!("%{b:02X}")).collect::<String>();
    let cells = [
        ("application/json", true),
        ("Application/JSON;charset=UTF-8", true),
        ("application/json ; charset=utf-8", true),
        ("\tapplication/json\t;\tcharset=utf-8\t", true),
        ("application/json;", false),
        ("text/json; charset=utf-8", false),
        (r#"application/json; note="any text""#, false),
        ("application/json; profile=x", false),
        ("application/json; charset=utf-8; note=x", false),
        ("application/json; note=x; charset=utf-8", false),
        ("application/json; charset=utf-8; charset=utf-8", false),
        (r#"application/json; charset="utf-8""#, false),
        ("text/json", false),
        ("application/problem+json", false),
    ];
    for (media, eligible) in cells {
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let site = host(planned(move || {
            count.fetch_add(1, Ordering::SeqCst);
            accept_all()
        }));
        // The refused one traps if it runs.
        let code = if eligible { echo_component() } else { trapping_wasm("no", "unreachable") };
        component(&site, PLAN, &format!("kind=function&produces={}", encoded(media)), code).await;
        let r = get(&site, PLAN).await;
        if eligible {
            assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "[]"), "{media}");
        } else {
            assert_refused(&r);
        }
        assert_eq!(asked.load(Ordering::SeqCst), usize::from(eligible), "{media}: the hook");
    }
}

#[tokio::test]
async fn execute_and_a_missing_verb_are_answered_before_the_preparation() {
    if js_runner().is_none() {
        return;
    }
    let (ran, asked) = (Witness::default(), Arc::new(AtomicUsize::new(0)));
    let count = asked.clone();
    let hook = move |_: &mut PrepareCall<'_>| {
        count.fetch_add(1, Ordering::SeqCst);
        accept_all()
    };
    let b = HostBuilder::new().register_site_prepare(PLAN, REV, hook.clone());
    let site = host(ran.on(b.register_site_prepare("open:none", REV, hook)));
    js(&site, "club:plan", "kind=function&calls=zz:ran&exec=owner", JS_ECHO).await;
    let r = stock(&site.st, "GET", "/act/club:plan", Some(&token("bob")), &[], None).await;
    assert_eq!((r.status, &r.json["restact_code"]), (StatusCode::FORBIDDEN, &json!("forbidden")), "{}", r.text);
    let r = get(&site, "open:none").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.text);
    assert_eq!((asked.load(Ordering::SeqCst), ran.ran()), (0, 0));
    let r = get(&site, PLAN).await;
    assert_eq!(r.status, StatusCode::OK, "the owner: {}", r.text);
    assert_eq!((asked.load(Ordering::SeqCst), ran.ran()), (1, 1));
}

#[tokio::test]
async fn any_parent_may_call_a_prepared_function() {
    if js_runner().is_none() {
        return;
    }
    let ran = Witness::default();
    let b = planned(|| Some(Preparation::accept(|_| true).input(json!("saved")))).register_native_verb(
        "zz:native",
        composing(VerbKind::Function, &[PLAN]),
        passes_on(PLAN),
    );
    let site = host(ran.on(b));
    js(&site, PLAN, ECHOES, JS_ECHO).await;
    let script = r#"function invoke(i){ return compose("club:plan"); }"#;
    js(&site, "zz:script", "kind=function&calls=club:plan", script).await;
    let mut parents = vec!["zz:native", "zz:script"];
    if py_runner().is_some() {
        let src = "def invoke(input):\n    return compose(\"club:plan\", \"\")\n";
        upload(&site, "zz:py", "text/x-python", "kind=function&calls=club:plan", src.into()).await;
        parents.push("zz:py");
    }
    for (n, parent) in parents.into_iter().enumerate() {
        let r = get(&site, parent).await;
        assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, r#"["saved"]"#), "{parent}");
        assert_eq!(ran.ran(), n + 1, "{parent}");
    }
}

// ---- failures --------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Fail {
    Nothing,
    None,
    Err,
    Panic,
    NoBytes,
    LateAccept,
    LateNone,
    LateErr,
    PredicateFalse,
    PredicateErr,
    PredicatePanic,
    PredicateLate,
    FailedRead,
}

fn failing(how: Fail, c: &mut PrepareCall<'_>) -> Result<Option<Preparation>, String> {
    let late = || std::thread::sleep(PAST_WALL);
    Ok(match how {
        Fail::Nothing => accept_all(),
        Fail::None => None,
        Fail::Err => return Err("boom\nforged".into()),
        Fail::Panic => panic!("boom"),
        Fail::NoBytes => Some(Preparation::accept(|_| true).max_bytes(0)),
        Fail::LateAccept => {
            late();
            accept_all()
        }
        Fail::LateNone => {
            late();
            None
        }
        Fail::LateErr => {
            late();
            return Err("boom".into());
        }
        Fail::PredicateFalse => Some(Preparation::accept(|_| false)),
        Fail::PredicateErr => Some(Preparation::accept(|_| Err::<bool, _>("boom"))),
        Fail::PredicatePanic => Some(Preparation::accept(|_| -> bool { panic!("boom") })),
        Fail::PredicateLate => Some(Preparation::accept(|a| {
            std::thread::sleep(a.deadline().saturating_duration_since(Instant::now()) + Duration::from_millis(200));
            true
        })),
        Fail::FailedRead => {
            let _ = c.read("club/nothing", "games", "admin");
            accept_all()
        }
    })
}

impl Fail {
    /// Status, code and detail, and whether the guest ran.
    fn outcome(self) -> (StatusCode, &'static str, &'static str, bool) {
        let refused = (StatusCode::UNPROCESSABLE_ENTITY, "result-refused", REFUSED);
        let failed = (StatusCode::INTERNAL_SERVER_ERROR, "internal", CHECK_FAILED);
        let late = (StatusCode::GATEWAY_TIMEOUT, "timeout", TIMED_OUT);
        let ((status, code, detail), ran) = match self {
            Self::Nothing => ((StatusCode::OK, "", ""), true),
            Self::None | Self::FailedRead => (refused, false),
            Self::Err | Self::Panic | Self::NoBytes => (failed, false),
            Self::LateAccept | Self::LateNone | Self::LateErr => (late, false),
            Self::PredicateFalse => (refused, true),
            Self::PredicateErr | Self::PredicatePanic => (failed, true),
            Self::PredicateLate => (late, true),
        };
        (status, code, detail, ran)
    }
}

/// One permit for wasm: a failure that kept it would leave the next call without.
#[tokio::test]
async fn each_failure_is_answered_and_the_next_call_works() {
    if js_runner().is_none() {
        return;
    }
    let (ran, how) = (Witness::default(), Arc::new(Mutex::new(Fail::Nothing)));
    let now = how.clone();
    let b = HostBuilder::new().register_site_prepare(PLAN, REV, move |c: &mut PrepareCall<'_>| {
        // Copied out, so that a panic poisons nothing.
        let how = *now.lock().unwrap();
        failing(how, c)
    });
    let limiter = Arc::new(tokio::sync::Semaphore::new(1));
    let one = limiter.clone();
    let site = host_tuned(ran.on(b), Arc::new(MemStore::new()), |_| {}, move |st| st.wasm_limiter = one);
    js(&site, PLAN, &format!("{ECHOES}&wall_ms={WALL_MS}"), JS_ECHO).await;
    let cells = [
        Fail::None,
        Fail::Err,
        Fail::Panic,
        Fail::NoBytes,
        Fail::LateAccept,
        Fail::LateNone,
        Fail::LateErr,
        Fail::PredicateFalse,
        Fail::PredicateErr,
        Fail::PredicatePanic,
        Fail::PredicateLate,
        Fail::FailedRead,
    ];
    for cell in cells {
        let (status, code, detail, guest) = cell.outcome();
        let before = ran.ran();
        *how.lock().unwrap() = cell;
        let r = get(&site, PLAN).await;
        assert_eq!((r.status, &r.json["restact_code"]), (status, &json!(code)), "{cell:?}: {}", r.text);
        assert_eq!(r.json["detail"], detail, "{cell:?}: {}", r.text);
        assert_absent(&r, "boom");
        assert_eq!(ran.ran(), before + usize::from(guest), "{cell:?}: whether the guest ran");
        assert_eq!(limiter.available_permits(), 1, "{cell:?}: the permit");
        *how.lock().unwrap() = Fail::Nothing;
        let r = get(&site, PLAN).await;
        assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "[]"), "after {cell:?}");
    }
}

#[tokio::test]
async fn a_preparation_that_fails_is_logged() {
    if js_runner().is_none() {
        return;
    }
    let (ran, how) = (Witness::default(), Arc::new(Mutex::new(Fail::Err)));
    let now = how.clone();
    let b = HostBuilder::new().register_site_prepare(PLAN, REV, move |c: &mut PrepareCall<'_>| {
        let how = *now.lock().unwrap();
        failing(how, c)
    });
    let site = host(ran.on(b));
    js(&site, PLAN, ECHOES, JS_ECHO).await;
    for mode in [Fail::Err, Fail::Panic] {
        *how.lock().unwrap() = mode;
        let capture = CaptureLayer::default();
        let out = {
            let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
            invoke(&site, PLAN, "")
        };
        assert!(matches!(&out, Err(InvokeError::Internal(m)) if m == CHECK_FAILED), "{mode:?}: {out:?}");
        let lines: Vec<String> =
            capture.events().iter().map(|e| e.fields.values().cloned().collect::<Vec<_>>().join(" ")).collect();
        let line = lines.iter().find(|l| l.contains("boom")).unwrap_or_else(|| panic!("{mode:?}: {lines:?}"));
        assert!(!line.contains("boom\nforged"), "{mode:?}: the text is escaped: {line:?}");
        assert!(line.contains(REV) && line.contains(PLAN), "{mode:?}: names the registration: {line}");
    }
    assert_eq!(ran.ran(), 0);
}

/// Each route fails on its first call and works on its second, in one tree whose fuel is one call's grant: a
/// failure that kept fuel or left its frame on the call stack would fail the second.
#[tokio::test]
async fn a_failed_preparation_gives_back_what_it_took() {
    if js_runner().is_none() {
        return;
    }
    const FUEL: u64 = 3_000_000_000;
    let cells = [
        ("club/none:plan", Fail::None),
        ("club/err:plan", Fail::Err),
        ("club/panic:plan", Fail::Panic),
        ("club/late:plan", Fail::LateAccept),
        ("club/read:plan", Fail::FailedRead),
        ("club/false:plan", Fail::PredicateFalse),
    ];
    let ran = Witness::default();
    let mut b = HostBuilder::new();
    for (route, how) in cells {
        let calls = AtomicUsize::new(0);
        b = b.register_site_prepare(route, REV, move |c: &mut PrepareCall<'_>| {
            let first = calls.fetch_add(1, Ordering::SeqCst) == 0;
            failing(if first { how } else { Fail::Nothing }, c)
        });
    }
    let root: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        let mut got = Vec::new();
        for (route, _) in cells {
            for _ in 0..2 {
                got.push(match ctx.compose(route, Vec::new()) {
                    Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                    Err(InvocationError { code, .. }) => code,
                });
            }
        }
        Ok(serde_json::to_vec(&got).expect("strings"))
    });
    let routes: Vec<&str> = cells.iter().map(|(r, _)| *r).collect();
    let mut s = composing(VerbKind::Function, &routes);
    s.limits.wall_clock_ms = 120_000;
    s.limits.fuel = FUEL;
    let site = host(ran.on(b.register_native_verb("zz:root", s, root)));
    js(&site, PLAN, &format!("{ECHOES}&wall_ms={WALL_MS}&fuel={FUEL}"), JS_ECHO).await;
    let got: Vec<String> = serde_json::from_slice(&invoke(&site, "zz:root", "").expect("root")).expect("strings");
    let want: Vec<&str> = cells.iter().flat_map(|(_, how)| [how.outcome().1, "[]"]).collect();
    assert_eq!(got, want);
    assert_eq!(ran.ran(), 7, "the six good calls, and the one whose predicate refused");
}

// ---- limits ----------------------------------------------------------------

#[tokio::test]
async fn an_input_over_the_cap_is_413_before_the_guest() {
    if js_runner().is_none() {
        return;
    }
    let (ran, len) = (Witness::default(), Arc::new(AtomicUsize::new(crate::MAX_REQUEST_BODY_BYTES - 1)));
    let now = len.clone();
    let b = planned(move || Some(Preparation::accept(|_| true).input(json!("x".repeat(now.load(Ordering::SeqCst))))));
    let site = host(ran.on(b));
    js(&site, PLAN, ECHOES, JS_ECHO).await;
    // Quoted, it is one byte over.
    let r = get(&site, PLAN).await;
    assert_eq!((r.status, &r.json["restact_code"]), (StatusCode::PAYLOAD_TOO_LARGE, &json!("payload-too-large")));
    assert!(!r.text.contains("xxxx"), "the input is in the answer");
    assert_eq!(ran.ran(), 0);
    len.store(3, Ordering::SeqCst);
    let r = get(&site, PLAN).await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, r#"["xxx"]"#));
    assert_eq!(ran.ran(), 1);
}

#[tokio::test]
async fn an_answer_over_max_bytes_is_refused_and_the_host_cap_wins() {
    if js_runner().is_none() {
        return;
    }
    let (limit, asked) = (Arc::new(AtomicUsize::new(20)), Arc::new(AtomicUsize::new(0)));
    let (now, count) = (limit.clone(), asked.clone());
    let b = planned(move || {
        let count = count.clone();
        let p = Preparation::accept(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            true
        });
        Some(p.max_bytes(now.load(Ordering::SeqCst)))
    });
    let site = host(b);
    // Twenty bytes, ten of them white space.
    let src = r#"function invoke(i){ return '["kumquat"]' + " ".repeat(9); }"#;
    js(&site, PLAN, "kind=function", src).await;
    let r = get(&site, PLAN).await;
    assert_eq!((r.status, r.text.len()), (StatusCode::OK, 20), "{}", r.text);
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    limit.store(19, Ordering::SeqCst);
    let r = get(&site, PLAN).await;
    assert_refused(&r);
    assert_absent(&r, WORD);
    assert_eq!(asked.load(Ordering::SeqCst), 1, "the predicate is not asked about an answer over the limit");

    limit.store(1, Ordering::SeqCst);
    let cap = crate::MAX_REQUEST_BODY_BYTES;
    component(&site, "club/at:plan", JSON_FUNCTION, zeros_component(cap)).await;
    component(&site, "club/over:plan", JSON_FUNCTION, zeros_component(cap + 1)).await;
    assert_refused(&get(&site, "club/at:plan").await);
    let r = get(&site, "club/over:plan").await;
    assert_problem(&r, StatusCode::INTERNAL_SERVER_ERROR, "internal", CHECK_FAILED);
}

/// A parent whose own wall, and the tree's clock, run out long after the prepared function's.
fn long_parent(b: HostBuilder) -> HostBuilder {
    let mut s = composing(VerbKind::Function, &[PLAN]);
    s.limits.wall_clock_ms = 90_000;
    s.limits.fuel = SPIN_FUEL;
    b.register_native_verb("zz:long", s, passes_on(PLAN))
}

/// More than a loop burns before any wall here ends it.
const SPIN_FUEL: u64 = 1_000_000_000_000;

#[tokio::test]
async fn preparation_time_comes_out_of_the_frames_wall() {
    if js_runner().is_none() {
        return;
    }
    let sleep = Arc::new(Mutex::new(Duration::ZERO));
    let now = sleep.clone();
    let b = planned(move || {
        let d = *now.lock().unwrap();
        std::thread::sleep(d);
        accept_all()
    });
    let mut slow = spec(VerbKind::Function);
    slow.limits.wall_clock_ms = 60_000;
    let held: NativeHandler = Arc::new(|_: &mut NativeCtx| {
        std::thread::sleep(Duration::from_secs(5));
        Ok(b"0".to_vec())
    });
    let site = host(long_parent(b.register_native_verb("zz:slow", slow, held)));
    let src =
        r#"function invoke(i){ compose("zz:slow"); let n = 0; for (let k = 0; k < 100000; k++) n += k; return []; }"#;
    js(&site, PLAN, "kind=function&calls=zz:slow&wall_ms=10000", src).await;
    let r = get(&site, "zz:long").await;
    assert_eq!(r.status, StatusCode::OK, "five seconds of ten: {}", r.text);
    // Six and five are past ten, though the guest alone is not.
    *sleep.lock().unwrap() = Duration::from_secs(6);
    let r = get(&site, "zz:long").await;
    assert_eq!((r.status, &r.json["restact_code"]), (StatusCode::GATEWAY_TIMEOUT, &json!("timeout")), "{}", r.text);
}

/// The guest is stopped when the frame's wall ends, not a full wall after it starts.
#[tokio::test]
async fn a_prepared_guest_is_stopped_at_the_frames_wall() {
    let entered = Arc::new(Mutex::new(None));
    let saw = entered.clone();
    let b = planned(move || {
        *saw.lock().unwrap() = Some(Instant::now());
        std::thread::sleep(Duration::from_secs(12));
        accept_all()
    });
    let site = host(long_parent(b));
    let spins = trapping_wasm("spin", "(loop $on (br $on)) (unreachable)");
    component(&site, PLAN, &format!("{JSON_FUNCTION}&wall_ms=16000&fuel={SPIN_FUEL}"), spins).await;
    let r = get(&site, "zz:long").await;
    let took = entered.lock().unwrap().expect("prepared").elapsed();
    assert_eq!((r.status, &r.json["restact_code"]), (StatusCode::GATEWAY_TIMEOUT, &json!("timeout")), "{}", r.text);
    // Sixteen seconds from the preparation; a wall counted from the guest ends after twenty-eight.
    assert!(took < Duration::from_secs(24), "{took:?}");
}

#[tokio::test]
async fn a_preparation_inside_a_shorter_parent_is_shown_the_parents_end() {
    if js_runner().is_none() {
        return;
    }
    let (ran, entered) = (Witness::default(), Arc::new(Mutex::new(None)));
    let deadline = Arc::new(Mutex::new(None));
    let saw = deadline.clone();
    let b = HostBuilder::new().register_site_prepare(PLAN, REV, move |c: &mut PrepareCall<'_>| {
        *saw.lock().unwrap() = Some(c.deadline());
        accept_all()
    });
    let start = entered.clone();
    let parent: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        *start.lock().unwrap() = Some(Instant::now());
        ctx.compose(PLAN, Vec::new())
    });
    let mut root = composing(VerbKind::Function, &["zz:parent"]);
    let mut middle = composing(VerbKind::Function, &[PLAN]);
    // Wide apart, so a loaded machine cannot confuse one wall with another.
    root.limits.wall_clock_ms = 60_000;
    middle.limits.wall_clock_ms = 10_000;
    let b = b.register_native_verb("zz:root", root, passes_on("zz:parent"));
    let site = host(ran.on(b.register_native_verb("zz:parent", middle, parent)));
    js(&site, PLAN, ECHOES, JS_ECHO).await;
    let r = get(&site, "zz:root").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let start = entered.lock().unwrap().expect("the parent ran");
    let shown = deadline.lock().unwrap().expect("prepared");
    assert!(shown <= start + Duration::from_secs(10), "the parent's ten seconds, not the child's thirty");
}

// ---- errors on a prepared route -------------------------------------------

/// Ends as its input says: a code thrown as a host-tagged error, or one of the named cases.
fn errors_script() -> String {
    format!(
        r#"function invoke(i){{ compose("zz:ran");
        if (i === "ok") return "[]";
        if (i === "plain") throw new Error("{WORD}");
        if (i === "undeclared") return compose("zz/nowhere:x");
        if (i === "native") return compose("zz:raises");
        if (i === "relay") return compose("zz:relay");
        if (i === "refused") return compose("zz:no");
        if (i === "limit") return compose("zz:spin");
        if (i === "trapped") return compose("zz:trap");
        if (i === "loop") for(;;){{}}
        throw new Error("\u{{1}}restact-host-error\u{{1}}" + i + "\u{{1}}{WORD}"); }}"#
    )
}

const ERROR_CALLS: &str = "kind=function&fuel=4000000000&calls=zz:ran,zz:raises,zz:relay,zz:no,zz:spin,zz:trap";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Broad {
    None,
    Accepts,
    Refuses,
    SkipsErrors,
}

async fn errors_site(broad: Broad, log: &Log, judged: &Arc<AtomicUsize>) -> Site {
    let asked = judged.clone();
    let b = planned(move || {
        let asked = asked.clone();
        Some(Preparation::accept(move |_| {
            asked.fetch_add(1, Ordering::SeqCst);
            true
        }))
    });
    let b = match broad {
        Broad::None => b,
        Broad::Accepts => check(b, Scope::route(PLAN), log, |_| true),
        Broad::Refuses => check(b, Scope::route(PLAN), log, |_| false),
        Broad::SkipsErrors => {
            b.register_site_check(Scope::route(PLAN), REV, log.hook(|_| false).skip([crate::site_checks::Skip::Errors]))
        }
    };
    let mut relay = composing(VerbKind::Function, &[]);
    relay.allowed_calls.insert("zz:ran".into());
    let b = b
        .register_native_verb("zz:raises", spec(VerbKind::Function), raises("sold-out", WORD))
        .register_native_verb("zz:relay", relay, passes_on("zz/nowhere:x"))
        .register_native_verb("zz:no", spec(VerbKind::Function), answers("{}"))
        .register_site_check(Scope::route("zz:no"), REV, Log::default().hook(|_| false));
    let site = host(Witness::default().on(b));
    js(&site, PLAN, ERROR_CALLS, &errors_script()).await;
    // Less fuel than the plan has, so the child runs out and the plan does not.
    js(&site, "zz:spin", "kind=function&fuel=100000000", "function invoke(i){ for(;;){} }").await;
    component(&site, "zz:trap", JSON_FUNCTION, trapping_wasm("gone", "unreachable")).await;
    site
}

#[tokio::test]
async fn an_error_on_a_prepared_route_is_replaced() {
    if js_runner().is_none() {
        return;
    }
    let raised = || RAISED.to_string();
    // The input, then the status, code and detail, and the code a check sees.
    let cells: Vec<(&str, u16, &str, String, &str)> = vec![
        ("invalid-input", 422, "invalid-input", raised(), "invalid-input"),
        ("forbidden", 403, "forbidden", raised(), "forbidden"),
        ("not-found", 404, "not-found", raised(), "not-found"),
        ("conflict", 409, "conflict", raised(), "conflict"),
        ("oops", 422, "invalid-input", raised(), "oops"),
        ("plain", 422, "invalid-input", raised(), "script-error"),
        ("verb-not-deployed", 404, "not-found", raised(), "not-found"),
        ("timeout", 422, "invalid-input", named("timeout"), "invalid-input"),
        ("unauthorized", 422, "invalid-input", named("unauthorized"), "invalid-input"),
        ("result-refused", 422, "invalid-input", named("result-refused"), "invalid-input"),
        ("native", 422, "invalid-input", raised(), "sold-out"),
        ("undeclared", 403, "not-declared", raised(), "not-declared"),
        ("relay", 403, "not-declared", raised(), "not-declared"),
        ("refused", 422, "result-refused", REFUSED.to_string(), "result-refused"),
        ("limit", 429, "cpu-budget", raised(), "cpu-budget"),
        ("trapped", 500, "trap", raised(), "trap"),
        // A runner's own code, thrown by the script.
        ("cpu-budget", 422, "invalid-input", raised(), "invalid-input"),
        ("memory-limit", 422, "invalid-input", raised(), "invalid-input"),
        ("internal", 422, "invalid-input", raised(), "invalid-input"),
        ("invalid-verb-response", 422, "invalid-input", raised(), "invalid-input"),
    ];
    for broad in [Broad::None, Broad::Accepts, Broad::Refuses, Broad::SkipsErrors] {
        let (log, judged) = (Log::default(), Arc::new(AtomicUsize::new(0)));
        let site = errors_site(broad, &log, &judged).await;
        for (input, status, code, detail, seen) in &cells {
            let row = format!("{broad:?}, {input}");
            let before = log.count();
            let r = get(&site, &format!("club:plan?input={input}")).await;
            if broad == Broad::Refuses {
                assert_refused(&r);
            } else {
                assert_eq!((r.status.as_u16(), &r.json["restact_code"]), (*status, &json!(code)), "{row}: {}", r.text);
                assert_eq!(r.json["detail"], detail.as_str(), "{row}: {}", r.text);
            }
            // The owner is told what the runtime said, which is no part of the answer's own words.
            if *input != "plain" {
                assert_absent(&r, WORD);
            }
            if matches!(broad, Broad::Accepts | Broad::Refuses) {
                assert_eq!(log.count(), before + 1, "{row}: the check sees the error");
                assert_eq!(log.last().code.as_deref(), Some(*seen), "{row}");
            } else {
                assert_eq!(log.count(), 0, "{row}");
            }
        }
        assert_eq!(judged.load(Ordering::SeqCst), 0, "{broad:?}: the predicate never judges an error");
        let r = get(&site, "club:plan?input=ok").await;
        if broad != Broad::Refuses && broad != Broad::SkipsErrors {
            assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "[]"), "{broad:?}: the control");
            assert_eq!(judged.load(Ordering::SeqCst), 1, "{broad:?}: the control");
        }
    }
}

#[tokio::test]
async fn a_scripts_uncaught_error_keeps_restact_failure_for_its_writer_only() {
    if js_runner().is_none() {
        return;
    }
    let judged = Arc::new(AtomicUsize::new(0));
    let site = errors_site(Broad::None, &Log::default(), &judged).await;
    for (who, told) in [("alice", true), ("bob", false)] {
        let r = stock(&site.st, "GET", "/act/club:plan?input=plain", Some(&token(who)), &[], None).await;
        assert_problem(&r, StatusCode::UNPROCESSABLE_ENTITY, "invalid-input", RAISED);
        assert_eq!(r.json.get("restact_failure").is_some(), told, "{who}: {}", r.text);
        assert_eq!(r.text.contains(WORD), told, "{who}: {}", r.text);
    }
}

#[tokio::test]
async fn a_message_replaced_here_stays_replaced_through_a_parent() {
    if js_runner().is_none() {
        return;
    }
    let judged = Arc::new(AtomicUsize::new(0));
    let site = errors_site(Broad::None, &Log::default(), &judged).await;
    let passes = r#"function invoke(i){ return compose("club:plan", "conflict"); }"#;
    js(&site, "zz:passes", "kind=function&calls=club:plan", passes).await;
    let catches = r#"function invoke(i){ try { compose("club:plan", "conflict"); return ["no error"]; }
        catch (e) { return String(e.message).split("\u{1}"); } }"#;
    js(&site, "zz:catches", "kind=function&calls=club:plan", catches).await;
    let r = get(&site, "zz:passes").await;
    assert_problem(&r, StatusCode::CONFLICT, "conflict", RAISED);
    assert_absent(&r, WORD);
    let r = get(&site, "zz:catches").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(r.text.contains(RAISED), "{}", r.text);
    assert_absent(&r, WORD);
}

/// The host's own end of a call is not replaced: the answer is the one a host with no preparation gives.
#[tokio::test]
async fn the_hosts_own_end_of_a_prepared_call_is_unchanged() {
    if js_runner().is_none() {
        return;
    }
    let answers = |b: HostBuilder| async move {
        let site = host(b);
        js(&site, "club:plan", "kind=function&fuel=50000000", "function invoke(i){ for(;;){} }").await;
        component(&site, "club/trap:plan", JSON_FUNCTION, trapping_wasm("gone", "unreachable")).await;
        let mut got: Vec<Resp> = Vec::new();
        for route in ["club:plan", "club/trap:plan"] {
            got.push(stock(&site.st, "GET", &format!("/act/{route}"), Some(&token("bob")), &[], None).await);
        }
        got.into_iter().map(|r| (r.status, r.text)).collect::<Vec<_>>()
    };
    let plain = answers(HostBuilder::new()).await;
    assert_eq!(plain[0].0, StatusCode::TOO_MANY_REQUESTS, "control: {}", plain[0].1);
    assert_eq!(answers(planned(accept_all)).await, plain);
}

// ---- the read set ----------------------------------------------------------

#[tokio::test]
async fn a_tree_that_took_a_prepared_input_sends_no_read_set() {
    if js_runner().is_none() {
        return;
    }
    let cells = [
        ("no preparation", None, true),
        ("an input left alone", Some(false), true),
        ("a replaced input", Some(true), false),
    ];
    for (row, replaces, sent) in cells {
        let ran = Witness::default();
        let mut b = HostBuilder::new();
        if let Some(replaces) = replaces {
            b = planned(move || {
                let p = Preparation::accept(|_| true);
                Some(if replaces { p.input(json!(1)) } else { p })
            });
        }
        let view: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
            ctx.get_at("pub/1", "k")?;
            ctx.compose(PLAN, Vec::new())?;
            Ok(b"{}".to_vec())
        });
        let mut s = composing(VerbKind::Function, &[PLAN]);
        s.granted_data = true;
        s.produces = Some(crate::discovery::PRESENTATION_MEDIA_TYPE.to_string());
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        store.put_attrs("pub/1", &[("k".to_string(), json!("v"))].into_iter().collect()).expect("seed");
        let site = host_on(ran.on(b.register_native_verb("zz:view", s, view)), store);
        js(&site, PLAN, ECHOES, JS_ECHO).await;
        let r = req(&site, "GET", "/act/zz:view", &[("prefer", "restact-compute-units")], None).await;
        assert_eq!(r.status, StatusCode::OK, "{row}: {}", r.text);
        assert_eq!(ran.ran(), 1, "{row}: the composed function ran");
        let field = r.headers.get("restact-read-set").and_then(|v| v.to_str().ok());
        assert_eq!(field, sent.then_some("pub/1"), "{row}");
        assert!(r.headers.get("restact-read-set-coarse").is_none(), "{row}");
        assert_eq!(r.headers.contains_key("restact-compute-units"), sent, "{row}");
    }
}
