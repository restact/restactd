//! The `response` setters and the assembled response through a real guest (ADR-0161 D8, D9, D11).
//!
//! The guest is `examples/http-probe` (world `plugin-object-compose-event-http-handler`). Its input
//! is a JSON array of ops, run in order; one op per entry:
//!
//! * `{"op":"set-status","value":<u16>}`, `{"op":"set-header","name":..,"value":..}` and
//!   `{"op":"set-content-type","value":..}` call the matching `response` setter. A setter that
//!   returns an error does not stop the script: the probe appends `ERR:<code>:<message>;` to the
//!   body and goes on.
//! * `{"op":"body","value":<string>}` appends the text to the body the verb returns.
//! * `{"op":"compose","route":<route>,"input":<string>}` calls `compose.invoke`, and appends the
//!   callee's output, or `ERR:<code>:<message>;` when it fails, to the body.
//! * `{"op":"trap"}` is a Wasm trap (`unreachable`).
//! * `{"op":"fail","code":..,"message":..}` returns an `invocation-error` from `invoke`.
//!
//! The returned payload is the appended body, empty when nothing appended. Each cell that expects a
//! refusal has a control that runs the same shape of call and is admitted.
//!
//! The fixtures are installed straight into the registry and the pre-instantiation cache, the way
//! `invoke_http_tests` does: deploy refuses the `request` and `response` imports until the handler
//! feature is on, and the carrier is what is under test.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::http_probe::probe_bytes;
use super::*;
use crate::http_verb::frame::HttpOutcome;
use crate::http_verb::frame_tests::entry;
use crate::http_verb::{HttpDecl, Redirects};
use crate::policy::Policy;
use crate::request::{with_request, RequestContext};
use crate::store::MemStore;
use serde_json::{json, Value};

const SHA: &str = "http-response-test:probe";

fn who(s: &str) -> Principal {
    Principal { subject: Some(s.into()), ..Default::default() }
}

/// An executor with the probe compiled and cached under one sha every verb below shares.
fn rig() -> WasmtimeExecutor {
    let store: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
    let e = WasmtimeExecutor::new(store).expect("executor");
    let (component, _census) =
        crate::compile_cache::load_component(None, &e.ctx.engine, &probe_bytes()).expect("the probe is a component");
    let ip = e.ctx.linker.instantiate_pre(&component).expect("the host defines every import the probe uses");
    let pre: VerbPre =
        Arc::new(PluginObjectComposeEventLlmHttpHandlerPre::new(ip).expect("the probe implements the verb world"));
    e.ctx.pre_cache.lock_safe().insert(SHA, pre, 0, &super::pre_cache::Key::Host);
    e
}

fn decl(produces: &[&str], redirects: Redirects) -> HttpDecl {
    HttpDecl {
        request_query: Vec::new(),
        request_query_any: false,
        request_headers: Vec::new(),
        produces: produces.iter().map(|s| s.to_string()).collect(),
        redirects,
        verify: None,
    }
}

/// Register the probe as `object:verb`, owned by alice, with the data and compose capabilities and an
/// edge to each of `calls`. `http` is the deployment's declaration; `None` is a verb that is not an
/// HTTP verb.
fn put(
    e: &WasmtimeExecutor,
    object: &str,
    verb: &str,
    kind: VerbKind,
    http: Option<HttpDecl>,
    produces: Option<&str>,
    calls: &[&str],
) {
    e.object_put(object, &who("alice"), crate::store::Attrs::new(), None)
        .unwrap_or_else(|er| panic!("seed {object}: {er:?}"));
    e.ctx.registry.insert(
        object,
        verb,
        DeployedVerb {
            call_owners: Default::default(),
            declared: Default::default(),
            owner_authored: false,
            code_writer: crate::registry::CodeWriter::NotOwner,
            anonymous_code: false,
            sha256: SHA.to_string(),
            kind,
            limits: Limits::default(),
            imports: [
                "rest-act:plugin/request@0.1.0",
                "rest-act:plugin/response@0.1.0",
                "rest-act:plugin/object@0.1.0",
                "rest-act:plugin/compose@0.1.0",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            allowed_calls: calls.iter().map(|s| s.to_string()).collect(),
            action_calls: Default::default(),
            policy: Policy::owner_only("alice"),
            granted_compose: true,
            granted_data: true,
            granted_event: false,
            granted_llm: false,
            source_media_type: "application/wasm".into(),
            source_sha256: None,
            produces: produces.map(str::to_string),
            description: None,
            requires: Vec::new(),
            http,
            schemas: Default::default(),
            data_properties: vec![],
            runs_as_owner: false,
            invoker_grant: false,
            invoker_via: Vec::new(),
            elevated: None,
            paused: false,
            code_fault: None,
            native: None,
        },
    );
}

/// An action that is an HTTP verb, with no redirect grant and no extra content type.
fn http_action(e: &WasmtimeExecutor, object: &str) -> String {
    put(e, object, "run", VerbKind::Action, Some(decl(&[], Redirects::None)), None, &[]);
    format!("{object}:run")
}

fn run(e: &WasmtimeExecutor, route: &str, ops: Vec<Value>) -> Result<HttpOutcome, InvokeError> {
    let method = if e.resolve_kind(route) == Some(VerbKind::Function) { "GET" } else { "POST" };
    e.invoke_http(route, None, &who("alice"), serde_json::to_vec(&ops).unwrap(), entry(method))
}

fn ok(r: Result<HttpOutcome, InvokeError>) -> HttpOutcome {
    r.unwrap_or_else(|e| panic!("expected an outcome, got {e:?}"))
}

/// The detail of a `500 invalid-verb-response`; any other result fails the test.
fn refused(r: Result<HttpOutcome, InvokeError>) -> String {
    match r {
        Err(InvokeError::Refused { code, detail }) => {
            assert_eq!(code, "invalid-verb-response", "{detail}");
            detail
        }
        other => panic!("expected a refusal (invalid-verb-response), got {other:?}"),
    }
}

fn header<'a>(o: &'a HttpOutcome, name: &str) -> Option<&'a str> {
    o.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

fn status(v: u16) -> Value {
    json!({"op": "set-status", "value": v})
}
fn hdr(n: &str, v: &str) -> Value {
    json!({"op": "set-header", "name": n, "value": v})
}
fn ctype(v: &str) -> Value {
    json!({"op": "set-content-type", "value": v})
}
fn body(v: &str) -> Value {
    json!({"op": "body", "value": v})
}

// ---- status and baseline ----

/// `the_probe_runs_and_a_verb_that_sets_nothing_answers_200`: Control for every cell below: the probe links, runs and returns its body, so a red cell is the
/// setters' gap and not a broken guest.
///
/// `a_status_outside_the_table_is_refused_and_an_admitted_one_is_not`: A status the table refuses is a `500 invalid-verb-response` whose detail names the call and the
/// rule. Controls: the same call shape with an admitted status.
///
/// `a_function_may_not_answer_201_and_an_action_may`: A function's table has no `201` or `202`; the same calls from an action are admitted.
// ---- the fixture, before anything depends on a setter ----
#[test]
fn baseline_status_replacement_and_table_rules() {
    let e = rig();

    // Probe runs and a verb that sets nothing answers 200.
    let r = http_action(&e, "pb/plain");
    let o = ok(run(&e, &r, vec![body("hello")]));
    assert_eq!((o.status, o.body.as_slice()), (200, &b"hello"[..]));
    assert!(o.headers.is_empty(), "{:?}", o.headers);
    assert_eq!(o.content_type, None);

    // The status a verb sets is the one returned (including >= 400 with body).
    let r = http_action(&e, "pb/st");
    let o = ok(run(&e, &r, vec![status(201), body("made")]));
    assert_eq!(o.status, 201);
    assert_eq!(o.body, b"made", "the body is the payload, untouched by the status");
    // A status of 400 or more is still served with the verb's body (ADR-0161 D9).
    let o = ok(run(&e, &r, vec![status(404), body("nope")]));
    assert_eq!((o.status, o.body.as_slice()), (404, &b"nope"[..]));

    // A later setter call replaces the earlier one.
    put(&e, "pb/rep", "run", VerbKind::Action, Some(decl(&["text/csv"], Redirects::None)), Some("text/plain"), &[]);
    let o = ok(run(
        &e,
        "pb/rep:run",
        vec![
            status(202),
            status(201),
            hdr("content-language", "en"),
            hdr("content-language", "fr"),
            ctype("text/plain"),
            ctype("text/csv"),
        ],
    ));
    assert_eq!(o.status, 201, "the second status replaces the first");
    let langs: Vec<_> = o.headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case("content-language")).collect();
    assert_eq!(langs.len(), 1, "a field is set at most once: {:?}", o.headers);
    assert_eq!(langs[0].1, "fr");
    assert_eq!(o.content_type.as_deref(), Some("text/csv"));

    // Status outside table refused; admitted ones pass.
    let r = http_action(&e, "pb/bad");
    for s in [500u16, 429, 304, 101, 301, 999] {
        let d = refused(run(&e, &r, vec![status(s)]));
        assert!(d.contains("response.set-status") && d.contains(&s.to_string()), "{s}: {d}");
    }
    for s in [200u16, 201, 202, 204, 400, 404, 422] {
        assert_eq!(ok(run(&e, &r, vec![status(s)])).status, s, "control: {s} is in an action's baseline");
    }

    // Function may not answer 201; action may.
    put(&e, "pb/fn", "view", VerbKind::Function, Some(decl(&[], Redirects::None)), None, &[]);
    let d = refused(run(&e, "pb/fn:view", vec![status(201)]));
    assert!(d.contains("response.set-status") && d.contains("201"), "{d}");
    assert_eq!(ok(run(&e, "pb/fn:view", vec![status(200)])).status, 200, "control: a function answers 200");
    let r = http_action(&e, "pb/ac");
    assert_eq!(ok(run(&e, &r, vec![status(201)])).status, 201, "control: an action answers 201");
}

// ---- the sticky refusal ----

/// `a_refused_setter_makes_the_outcome_500_with_the_first_refusals_detail`: The first refused call decides the outcome, even when the verb then sets a valid status and
/// returns normally; its detail names that call, and a later refusal never replaces it.
///
/// `a_guest_error_after_a_refused_setter_is_still_the_refusal`: A guest that returns its own `invocation-error` after a refusal still answers the refusal. A
/// control with no refusal passes the guest's error through.
///
/// `a_trap_after_a_refused_setter_is_the_traps_outcome`: A trap, or a limit failure, wins over the refusal. Control: the trap alone is the same outcome.
#[test]
fn sticky_refusal_guest_error_and_trap_precedence() {
    let e = rig();

    // First refused setter decides 500 detail; later refusal does not replace it.
    let r = http_action(&e, "pb/sticky");
    let d = refused(run(&e, &r, vec![hdr("x-foo", "1"), status(500), status(201), body("ignored")]));
    assert!(d.contains("response.set-header") && d.contains("x-foo"), "names the first refused call and field: {d}");
    assert!(!d.contains("set-status"), "a later refusal never replaces the first: {d}");
    let d = refused(run(&e, &r, vec![status(500), status(201), hdr("x-foo", "1")]));
    assert!(d.contains("response.set-status") && d.contains("500") && !d.contains("x-foo"), "{d}");
    // Control: the same script without the refused calls is the verb's own answer.
    let o = ok(run(&e, &r, vec![status(201), hdr("content-language", "en"), body("fine")]));
    assert_eq!((o.status, o.body.as_slice()), (201, &b"fine"[..]));

    // Guest error after refused setter is still the refusal; control passes guest error through.
    let r = http_action(&e, "pb/gerr");
    let fail = json!({"op": "fail", "code": "invalid-input", "message": "my own"});
    match run(&e, &r, vec![fail.clone()]) {
        Err(InvokeError::Guest { code, message }) => {
            assert_eq!((code.as_str(), message.as_str()), ("invalid-input", "my own"))
        }
        other => panic!("control: with nothing refused the guest's error stands: {other:?}"),
    }
    let d = refused(run(&e, &r, vec![status(500), fail]));
    assert!(d.contains("response.set-status"), "{d}");

    // Trap wins over refused setter.
    let r = http_action(&e, "pb/trap");
    let alone = run(&e, &r, vec![json!({"op": "trap"})]).expect_err("control: the probe traps");
    assert!(matches!(alone, InvokeError::VerbFailed(ref f) if f.code() == "trap"), "{alone:?}");
    let got = run(&e, &r, vec![status(500), json!({"op": "trap"})]).expect_err("trap");
    assert!(matches!(got, InvokeError::VerbFailed(ref f) if f.code() == "trap"), "a trap wins over a refusal: {got:?}");
}

// ---- the assembled response ----

/// `a_redirect_needs_the_grant_the_right_status_for_its_kind_and_a_location`: Redirects: the status is refused without the grant, a function redirects with 302 and an action
/// with 303 (each refused from the other), and a redirect needs its `Location`.
///
/// `an_accessor_named_verb_gets_the_accessor_status_subset_on_its_route`: A verb named for an accessor gets the accessor's status subset on its own route: no `204` for
/// `get`, no `201` for `update`. `create` answers `201` (control).
#[test]
fn assembled_204_redirects_and_accessor_subset() {
    let e = rig();

    // 204 body rule.
    let r = http_action(&e, "pb/nc");
    let d = refused(run(&e, &r, vec![status(204), body("x")]));
    assert!(d.contains("204") && d.contains("body"), "{d}");
    let o = ok(run(&e, &r, vec![status(204)]));
    assert_eq!((o.status, o.body.len()), (204, 0), "control");
    // The body is never cut silently: the same body under 200 is served whole.
    assert_eq!(ok(run(&e, &r, vec![status(200), body("x")])).body, b"x");

    // Redirects need grant, kind-matched status, and Location.
    put(&e, "pb/fn0", "view", VerbKind::Function, Some(decl(&[], Redirects::None)), None, &[]);
    put(&e, "pb/fn1", "view", VerbKind::Function, Some(decl(&[], Redirects::SameOrigin)), None, &[]);
    put(&e, "pb/ac0", "run", VerbKind::Action, Some(decl(&[], Redirects::None)), None, &[]);
    put(&e, "pb/ac1", "run", VerbKind::Action, Some(decl(&[], Redirects::SameOrigin)), None, &[]);
    let go = |s: u16| vec![status(s), hdr("location", "/act/x")];
    // 302 without the grant.
    let d = refused(run(&e, "pb/fn0:view", go(302)));
    assert!(d.contains("302") && d.contains("grant"), "{d}");
    // 303 from a function, grant or not: the detail says which status applies.
    for r in ["pb/fn0:view", "pb/fn1:view"] {
        let d = refused(run(&e, r, go(303)));
        assert!(d.contains("303") && d.contains("302"), "{r}: {d}");
    }
    // 302 from an action, grant or not.
    for r in ["pb/ac0:run", "pb/ac1:run"] {
        let d = refused(run(&e, r, go(302)));
        assert!(d.contains("302") && d.contains("303"), "{r}: {d}");
    }
    // 303 from an action without the grant.
    let d = refused(run(&e, "pb/ac0:run", go(303)));
    assert!(d.contains("303") && d.contains("grant"), "{d}");
    // Controls: with the grant and a Location each kind redirects with its own status.
    for (r, s) in [("pb/fn1:view", 302u16), ("pb/ac1:run", 303)] {
        let o = ok(run(&e, r, go(s)));
        assert_eq!(o.status, s, "{r}");
        assert_eq!(header(&o, "location"), Some("/act/x"), "{r}: the Location the server sends");
    }
    // The granted redirect still needs its Location, and a Location needs a status that carries one.
    let d = refused(run(&e, "pb/ac1:run", vec![status(303)]));
    assert!(d.contains("303") && d.contains("Location"), "{d}");
    let d = refused(run(&e, "pb/ac1:run", vec![status(200), hdr("location", "/act/x")]));
    assert!(d.contains("Location"), "{d}");

    // Accessor-named verbs get the accessor status subset.
    put(&e, "pb/acg", "get", VerbKind::Function, Some(decl(&[], Redirects::None)), None, &[]);
    put(&e, "pb/acu", "update", VerbKind::Action, Some(decl(&[], Redirects::None)), None, &[]);
    put(&e, "pb/acc", "create", VerbKind::Action, Some(decl(&[], Redirects::None)), None, &[]);
    let d = refused(run(&e, "pb/acg:get", vec![status(204)]));
    assert!(d.contains("response.set-status") && d.contains("204") && d.contains("get"), "{d}");
    let d = refused(run(&e, "pb/acu:update", vec![status(201)]));
    assert!(d.contains("response.set-status") && d.contains("201") && d.contains("update"), "{d}");
    assert_eq!(ok(run(&e, "pb/acc:create", vec![status(201)])).status, 201, "control: create answers 201");
    assert_eq!(ok(run(&e, "pb/acu:update", vec![status(204)])).status, 204, "control: update answers 204");
    assert_eq!(ok(run(&e, "pb/acg:get", vec![status(200)])).status, 200, "control: get answers 200");
}

// ---- header fields ----

/// `a_header_name_with_a_bidi_control_is_refused_without_echoing_it`: A field name that is not a token is never echoed: the detail carries the placeholder and no
/// control or format character, so a verb cannot write into the server's own refusal.
///
/// `a_header_value_is_checked_at_the_call_and_a_disposition_is_rebuilt`: A value the rules refuse is refused at the call, and what is sent for `Content-Disposition` is the
/// host's own rebuild: no other parameter survives.
///
/// `an_empty_file_name_through_the_setter_sends_the_type_alone`: An empty file name is no name: the field is the type alone, and the call leaves no refusal behind.
#[test]
fn header_allowlist_bidi_disposition_and_empty_filename() {
    let e = rig();

    // Header allowlist and Cache-Control function-only rule.
    let r = http_action(&e, "pb/hd");
    for name in ["x-foo", "set-cookie", "etag", "content-length"] {
        let d = refused(run(&e, &r, vec![hdr(name, "v")]));
        assert!(d.contains("response.set-header") && d.contains(name), "{name}: {d}");
    }
    let o = ok(run(&e, &r, vec![hdr("content-language", "en")]));
    assert_eq!(header(&o, "content-language"), Some("en"), "control: {:?}", o.headers);
    // Cache-Control is a function's alone: an action's is refused, a function's is sent.
    let d = refused(run(&e, &r, vec![hdr("cache-control", "no-store")]));
    assert!(d.contains("response.set-header") && d.contains("cache-control") && d.contains("action"), "{d}");
    put(&e, "pb/hdf", "view", VerbKind::Function, Some(decl(&[], Redirects::None)), None, &[]);
    let o = ok(run(&e, "pb/hdf:view", vec![hdr("cache-control", "no-store")]));
    assert_eq!(header(&o, "cache-control"), Some("no-store"), "control: {:?}", o.headers);

    // Header name with bidi control is refused without echoing it.
    let r = http_action(&e, "pb/bidi");
    let d = refused(run(&e, &r, vec![hdr("x foo\u{202e}", "v")]));
    assert!(d.contains("response.set-header") && d.contains("(unprintable field name)"), "{d}");
    assert!(!d.chars().any(|c| c.is_control() || c == '\u{202e}') && !d.contains("x foo"), "{d}");

    // Header value checked at call, Content-Disposition rebuilt, empty filename sends type alone.
    let r = http_action(&e, "pb/hv");
    let d = refused(run(&e, &r, vec![hdr("content-language", "en\r\nx-evil: 1")]));
    assert!(d.contains("response.set-header") && d.contains("content-language"), "{d}");
    let d = refused(run(&e, &r, vec![hdr("content-disposition", "attachment; filename=\"../x\"")]));
    assert!(d.contains("response.set-header"), "{d}");
    let o = ok(run(&e, &r, vec![hdr("content-disposition", "attachment; filename=report.csv")]));
    let cd = header(&o, "content-disposition").expect("sent");
    assert!(cd.starts_with("attachment") && cd.contains("report.csv"), "{cd}");
    let o = ok(run(&e, &r, vec![hdr("content-disposition", "attachment; filename=\"\""), body("x")]));
    assert_eq!(o.status, 200);
    assert_eq!(header(&o, "content-disposition"), Some("attachment"));
    let o =
        ok(run(&e, &r, vec![hdr("content-disposition", "attachment; filename=\"\""), hdr("content-language", "en")]));
    assert_eq!(header(&o, "content-language"), Some("en"), "a later setter call still works");
}

// ---- content type and failed frame discard ----

/// `a_failed_frame_leaves_the_content_type_channel_empty`: The content-type channel `RequestContext` carries is written only by a frame that returns: a
/// trap, an `invocation-error` and a refusal leave it empty. Control: a successful return writes it.
///
/// `a_failed_frame_returns_no_outcome`: The same discard through `invoke_http`'s outcome: no part of a failed frame's response is
/// returned, so a trap after a valid status leaves nothing to read.
// ---- content type ----
#[test]
fn content_type_declared_and_failed_frame_discards_channels() {
    let e = rig();

    // Content-Type must be one the verb declares.
    put(&e, "pb/ct", "run", VerbKind::Action, Some(decl(&["text/csv"], Redirects::None)), Some("text/plain"), &[]);
    let route = "pb/ct:run";
    for bad in
        ["text/html", "application/problem+json", "text/event-stream", "text/csv, text/plain", "text/csv\r\nx: y"]
    {
        let d = refused(run(&e, route, vec![ctype(bad)]));
        assert!(d.contains("response.set-content-type"), "{bad}: {d}");
    }
    // Controls: the produces type, an http_produces type, and one with a parameter.
    for good in ["text/plain", "text/csv", "text/csv; charset=utf-8"] {
        assert_eq!(ok(run(&e, route, vec![ctype(good)])).content_type.as_deref(), Some(good));
    }
    assert_eq!(
        ok(run(&e, route, vec![body("x")])).content_type,
        None,
        "control: a verb that sets none leaves the declared default to the edge"
    );

    // Failed frame leaves RequestContext channels empty.
    put(&e, "pb/ch", "run", VerbKind::Action, Some(decl(&["text/csv"], Redirects::None)), None, &[]);
    let channel = |ops: Vec<Value>| {
        let ctx = Arc::new(RequestContext::new("POST", vec![]));
        let r = with_request(ctx.clone(), || run(&e, "pb/ch:run", ops));
        (r, (ctx.response_content_type(), ctx.http_response()))
    };
    let (r, ct) = channel(vec![ctype("text/csv"), body("x")]);
    ok(r);
    assert_eq!(ct.0.as_deref(), Some("text/csv"), "control: a successful return writes the channel");
    assert!(ct.1.is_some(), "control: a successful return writes the status channel");
    let (r, ct) = channel(vec![ctype("text/csv"), json!({"op": "trap"})]);
    assert!(matches!(r, Err(InvokeError::VerbFailed(ref f)) if f.code() == "trap"), "{r:?}");
    assert_eq!(ct, (None, None), "a trap discards what the verb set");
    let (r, ct) = channel(vec![ctype("text/csv"), json!({"op": "fail", "code": "invalid-input", "message": "m"})]);
    assert!(matches!(r, Err(InvokeError::Guest { .. })), "{r:?}");
    assert_eq!(ct, (None, None), "an invocation-error discards what the verb set");
    let (r, ct) = channel(vec![ctype("text/csv"), status(500)]);
    refused(r);
    assert_eq!(ct, (None, None), "a refused frame discards what the verb set");

    // Failed frame returns no outcome.
    let r = http_action(&e, "pb/fo");
    assert!(run(&e, &r, vec![status(201), json!({"op": "trap"})]).is_err());
    assert!(run(&e, &r, vec![status(201), json!({"op": "fail", "code": "invalid-input", "message": "m"})]).is_err());
    assert_eq!(ok(run(&e, &r, vec![status(201)])).status, 201, "control");
}

// ---- non-HTTP verbs and frame isolation ----

/// `a_plain_verb_calling_a_setter_is_refused_naming_the_call_and_the_declaration`: A setter called by a verb deployed without `http=true` is refused, and the detail names the call
/// and the declaration it needs. Control: the same call from an `http=true` deployment is admitted.
///
/// `a_composed_childs_setter_calls_never_reach_the_roots_outcome`: Each frame keeps its own response state: a composed child's setters, admitted or refused, never
/// reach the root's outcome. Controls: the root's own setters do, and the child's output is the body.
/// The child is a function: an HTTP verb composes functions only.
///
/// `a_childs_refused_setter_does_not_poison_the_roots_response`: A child whose own setter is refused fails in its own frame; the root sees an error from its
/// `compose.invoke`, the child's detail reaches it, and the root's outcome is not refused for it.
///
/// `a_plain_child_calling_a_setter_is_refused_in_its_own_frame_only`: A non-HTTP child calling a setter is refused with the declaration it lacks, and that does not
/// reach an HTTP root. Control: the root's own admitted setter is its outcome.
// ---- a verb that is not an HTTP verb ----
#[test]
fn plain_verb_refusal_and_composed_frame_isolation() {
    let e = rig();

    // Plain verb calling any setter is refused naming call and http=true.
    put(&e, "pb/plain", "run", VerbKind::Action, None, None, &[]);
    put(&e, "pb/http", "run", VerbKind::Action, Some(decl(&["text/csv"], Redirects::None)), None, &[]);
    let cases: [(&str, Value, &str); 3] = [
        ("setStatus", status(201), "response.set-status"),
        ("setHeader", hdr("content-language", "en"), "response.set-header"),
        ("setContentType", ctype("text/csv"), "response.set-content-type"),
    ];
    for (what, op, call) in cases {
        let d = refused(run(&e, "pb/plain:run", vec![op.clone()]));
        assert!(d.contains(call) && d.contains("http=true"), "{what}: {d}");
        // Sticky: the verb then returning normally changes nothing.
        refused(run(&e, "pb/plain:run", vec![op.clone(), body("fine")]));
        // Control.
        ok(run(&e, "pb/http:run", vec![op, body("fine")]));
    }

    // Composed child's setters never reach root's outcome.
    put(&e, "pb/kid", "view", VerbKind::Function, Some(decl(&["text/csv"], Redirects::None)), None, &[]);
    put(&e, "pb/root", "run", VerbKind::Action, Some(decl(&[], Redirects::None)), None, &["pb/kid:view"]);
    let child = json!({"op": "compose", "route": "pb/kid:view", "input": serde_json::to_string(&json!([
        status(200), hdr("content-language", "fr"), ctype("text/csv"), body("kid-body")
    ])).unwrap()});
    let o = ok(run(&e, "pb/root:run", vec![child.clone()]));
    assert_eq!(o.body, b"kid-body", "control: the child ran and its output is the root's body");
    assert_eq!(o.status, 200, "the child's status is its own");
    assert!(o.headers.is_empty(), "the child's header fields are its own: {:?}", o.headers);
    assert_eq!(o.content_type, None, "the child's content type is its own");
    // Control: the root's own setters, beside the child's call, are the outcome.
    let o = ok(run(&e, "pb/root:run", vec![status(202), child]));
    assert_eq!((o.status, o.body.as_slice()), (202, &b"kid-body"[..]));

    // Child's refused setter does not poison root's response.
    put(&e, "pb/kid2", "view", VerbKind::Function, Some(decl(&[], Redirects::None)), None, &[]);
    put(&e, "pb/root2", "run", VerbKind::Action, Some(decl(&[], Redirects::None)), None, &["pb/kid2:view"]);
    // 201 is not in a function's table.
    let bad_child = json!({"op": "compose", "route": "pb/kid2:view", "input": serde_json::to_string(&json!([status(201)])).unwrap()});
    let o = ok(run(&e, "pb/root2:run", vec![status(202), bad_child]));
    assert_eq!(o.status, 202, "the root's own status stands");
    let text = String::from_utf8_lossy(&o.body).to_string();
    assert!(
        text.starts_with("ERR:") && text.contains("response.set-status"),
        "the root saw the child's refusal: {text}"
    );

    // Plain child calling setter is refused in its own frame only.
    put(&e, "pb/kid3", "view", VerbKind::Function, None, None, &[]);
    put(&e, "pb/root3", "run", VerbKind::Action, Some(decl(&[], Redirects::None)), None, &["pb/kid3:view"]);
    let child = json!({"op": "compose", "route": "pb/kid3:view", "input": serde_json::to_string(&json!([status(200)])).unwrap()});
    let o = ok(run(&e, "pb/root3:run", vec![status(202), child]));
    assert_eq!(o.status, 202);
    let text = String::from_utf8_lossy(&o.body).to_string();
    assert!(text.contains("ERR:") && text.contains("response.set-status") && text.contains("http=true"), "{text}");
}

// ---- composition (ADR-0161 D15) ----

/// The draft's composition table: a composed HTTP verb's status of 400 or more reaches its caller as an
/// `invocation-error` with this code and a message that names the status. Each row runs under an HTTP
/// root and under a plain one, so the mapping is the child's, not the caller's.
const COMPOSITION_TABLE: [(u16, &str); 7] = [
    (400, "invalid-input"),
    (415, "invalid-input"),
    (422, "invalid-input"),
    (403, "forbidden"),
    (404, "not-found"),
    (410, "not-found"),
    (409, "conflict"),
];

/// The root's outcome after its `compose` op: its body holds the callee's output, or `ERR:<code>:<message>;`.
fn composed_outcome(e: &WasmtimeExecutor, root: &str, child_route: &str, child_ops: Vec<Value>) -> HttpOutcome {
    let call = json!({"op": "compose", "route": child_route, "input": serde_json::to_string(&child_ops).unwrap()});
    ok(run(e, root, vec![call]))
}

fn composed(e: &WasmtimeExecutor, root: &str, child_route: &str, child_ops: Vec<Value>) -> String {
    String::from_utf8_lossy(&composed_outcome(e, root, child_route, child_ops).body).into_owned()
}

/// `a_composed_http_function_below_400_returns_its_body`: The control for the table: a child below 400 returns its body.
///
/// `a_composed_302_returns_the_body_as_a_success`: A `302` is below 400, so a composed child that redirects (under its grant) returns its body as a
/// success; the `Location` is a header field and is dropped.
#[test]
fn composition_status_table_and_below_400() {
    let e = rig();
    for (n, (st, code)) in COMPOSITION_TABLE.iter().enumerate() {
        let kid = format!("pb/ct{n}");
        put(&e, &kid, "view", VerbKind::Function, Some(decl(&[], Redirects::None)), None, &[]);
        let child_route = format!("{kid}:view");
        let calls = [child_route.as_str()];
        // An HTTP root, and a root that is not an HTTP verb.
        let http_root = format!("pb/ctr{n}");
        let plain_root = format!("pb/ctp{n}");
        put(&e, &http_root, "run", VerbKind::Action, Some(decl(&[], Redirects::None)), None, &calls);
        put(&e, &plain_root, "run", VerbKind::Action, None, None, &calls);
        for root in [format!("{http_root}:run"), format!("{plain_root}:run")] {
            let o = composed_outcome(
                &e,
                &root,
                &child_route,
                vec![status(*st), hdr("content-language", "fr"), body("kid-body-must-not-pass")],
            );
            let text = String::from_utf8_lossy(&o.body).into_owned();
            // A failed child leaves the root's own outcome untouched: no status, field or type of the child's.
            assert_eq!(o.status, 200, "{root}: the child's {st} is not the root's status");
            assert!(o.headers.is_empty(), "{root}: the child's header fields are dropped: {:?}", o.headers);
            assert_eq!(o.content_type, None, "{root}: the child's content type is dropped");
            assert!(
                text.starts_with(&format!("ERR:{code}:")),
                "{root}: a child answering {st} must reach the caller as `{code}`, got `{text}`"
            );
            assert!(text.contains(&st.to_string()), "{root}: the message names the status {st}: `{text}`");
            assert!(
                !text.contains("kid-body-must-not-pass"),
                "{root}: a failed child's body is not passed up: `{text}`"
            );
        }
    }

    // Control: below 400 (200 and 302) returns body as success.
    put(&e, "pb/cb", "view", VerbKind::Function, Some(decl(&[], Redirects::None)), None, &[]);
    put(&e, "pb/cbr", "run", VerbKind::Action, Some(decl(&[], Redirects::None)), None, &["pb/cb:view"]);
    let text =
        composed(&e, "pb/cbr:run", "pb/cb:view", vec![status(200), hdr("content-language", "fr"), body("kid-body")]);
    assert_eq!(text, "kid-body", "control: an HTTP child answering 200 returns its body");

    put(&e, "pb/c3", "view", VerbKind::Function, Some(decl(&[], Redirects::SameOrigin)), None, &[]);
    put(&e, "pb/c3r", "run", VerbKind::Action, Some(decl(&[], Redirects::None)), None, &["pb/c3:view"]);
    let text =
        composed(&e, "pb/c3r:run", "pb/c3:view", vec![hdr("location", "/elsewhere"), status(302), body("moved-body")]);
    assert_eq!(text, "moved-body", "a composed 302 is a success holding the body, not an error and not a header");
}

// ---- the spelling a component's refusal uses, and the frame mode a run is sent in ----

/// `a_component_setter_refusal_names_the_wit_spelling`: A component's refused setter names the WIT call it made, kebab-case, and never the camelCase
/// the JavaScript runner spells. The control is the same call with an admitted status.
///
/// `an_http_verb_runs_in_mode_0x03_and_a_plain_verb_in_0x01`: The host picks the frame mode for a run: an HTTP verb's is 0x03, every other script verb's 0x01.
/// Validate stays 0x02. This pins the choice itself, from the deployed record.
#[test]
fn component_wit_spelling_and_frame_mode() {
    use crate::wasm_exec::frame::{run_mode, FRAME_VALIDATE};
    let e = rig();

    // Refusal names WIT kebab-case spelling, not JS/Python camel/snake case.
    let r = http_action(&e, "pb/spell");
    let d = refused(run(&e, &r, vec![status(99)]));
    assert!(d.contains("response.set-status") && d.contains("99"), "{d}");
    assert!(!d.contains("setStatus") && !d.contains("set_status"), "{d}");
    let d = refused(run(&e, &r, vec![hdr("x-foo", "1")]));
    assert!(d.contains("response.set-header") && d.contains("x-foo") && !d.contains("setHeader"), "{d}");
    let d = refused(run(&e, &r, vec![ctype("text/x-undeclared")]));
    assert!(d.contains("response.set-content-type") && !d.contains("setContentType"), "{d}");
    assert_eq!(ok(run(&e, &r, vec![status(200)])).status, 200, "control: an admitted status is not refused");

    // Frame mode 0x03 for HTTP verbs, 0x01 for plain, 0x02 for validate.
    put(&e, "pb/m", "web", VerbKind::Action, Some(decl(&[], Redirects::None)), None, &[]);
    put(&e, "pb/m", "plain", VerbKind::Action, None, None, &[]);
    put(&e, "pb/m", "fweb", VerbKind::Function, Some(decl(&[], Redirects::None)), None, &[]);
    put(&e, "pb/m", "fplain", VerbKind::Function, None, None, &[]);
    for (verb, want) in [("web", 0x03u8), ("fweb", 0x03), ("plain", 0x01), ("fplain", 0x01)] {
        let dv = e.ctx.registry.resolve("pb/m", verb).expect("registered");
        assert_eq!(run_mode(&dv), want, "{verb}");
    }
    assert_eq!(FRAME_VALIDATE, 0x02, "validate keeps its byte");
}
