//! Member lists (ADR-0042): `prop:<name>` admits each text element of a list, and a verb cannot change a list
//! that the object's own `$policy` names. The native cells run on every backend; the guest cells add process
//! isolation.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::policy::{PropAcl, PropScope, PropertyDef, Subject};
use crate::store::Store;
use crate::tests::grants_tests::{backends, token, token_with};
use crate::tests::replay_floor_tests::{assert_resume_withholds, Cur, Fx};
use crate::tests::set_subject_tests::{self as guest, CONSENT_SCOPE};
use crate::wasm_exec::{NativeCtx, NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};
use crate::InvocationError;

// ---- the native fixture ---------------------------------------------------------------------------

pub(crate) type Mid = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

/// `(code, message)` of one command: `("ok", "")` or the refusal.
pub(crate) type Outcome = (String, String);

fn line(r: Result<(), InvocationError>) -> String {
    match r {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("ERR:{}:{}", e.code, e.message),
    }
}

/// One command per line, one result line each; a JSON argument holds no space. `pause` runs what the
/// test left in `mid`, after the calls before it and before the commit.
pub(crate) fn interpreter(mid: Mid) -> NativeHandler {
    Arc::new(move |ctx: &mut NativeCtx| {
        let input = String::from_utf8(ctx.input().to_vec()).unwrap();
        let mut out: Vec<String> = Vec::new();
        for l in input.lines().filter(|l| !l.is_empty()) {
            let w: Vec<&str> = l.split(' ').collect();
            let a = |i: usize| w.get(i).copied().unwrap_or("");
            let j = |i: usize| serde_json::from_str::<Value>(a(i)).expect("json argument");
            out.push(match w[0] {
                "set" => line(ctx.set(a(1), a(2))),
                "setj" => line(ctx.set_value(a(1), &j(2))),
                "sub" => line(ctx.set_subject(a(1))),
                "rm" => line(ctx.remove(a(1))),
                "setat" => line(ctx.set_at(a(1), a(2), a(3))),
                "setatj" => line(ctx.set_value_at(a(1), a(2), &j(3))),
                "subat" => line(ctx.set_subject_at(a(1), a(2))),
                "rmat" => line(ctx.remove_at(a(1), a(2))),
                "delat" => line(ctx.delete_at(a(1))),
                "query" => match ctx.query(a(1), None, false, None, 100, None) {
                    Ok((rows, _)) => rows.iter().map(|r| r.path.clone()).collect::<Vec<_>>().join(";"),
                    Err(e) => format!("ERR:{}:{}", e.code, e.message),
                },
                "pause" => {
                    let hook = mid.lock().unwrap().take();
                    if let Some(f) = hook {
                        f();
                    }
                    "ok".into()
                }
                other => panic!("unknown command {other}"),
            });
        }
        Ok(out.join("\n").into_bytes())
    })
}

fn declared() -> Vec<PropertyDef> {
    let def = |name: &str, final_: bool, read: Vec<Subject>| PropertyDef {
        name: name.to_string(),
        scope: PropScope::Instance,
        final_,
        ty: None,
        default: None,
        max_bytes: None,
        inherit: false,
        acl: PropAcl { read, write: vec![Subject::Public] },
    };
    vec![
        def("once", true, vec![Subject::Public]),
        def("gated", false, vec![Subject::Owner, Subject::Prop("members".into())]),
    ]
}

/// alice owns every object and the native verb `<root>/{id}:run`; bob is the second writer.
pub(crate) struct Nat {
    pub(crate) fx: Fx,
    mid: Mid,
    pub(crate) alice: String,
    pub(crate) bob: String,
}

fn consenting(sub: &str) -> String {
    token_with(sub, json!({ "scope": CONSENT_SCOPE }))
}

pub(crate) fn native(store: Arc<dyn Store>, atomic: bool) -> Nat {
    native_with(store, atomic, "owner,code:owner")
}

/// `native` on a host whose default publish list is `publish_default`.
fn native_with(store: Arc<dyn Store>, atomic: bool, publish_default: &str) -> Nat {
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_publish_default(publish_default).expect("the host's default is valid");
    exec.set_atomic_invocation(atomic);
    exec.set_policy_inheritance(true);
    let bus = exec.event_bus();
    let exec = Arc::new(exec);
    let mut fx = Fx::over(store, exec.clone(), bus, true);
    Arc::get_mut(&mut fx.st).expect("the only holder").mcp_enabled = true;
    let mid = Mid::default();
    let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
    spec.granted_data = true;
    spec.limits.wall_clock_ms = 60_000;
    spec.data_properties = declared();
    exec.register_native_verb(&fx.p("{id}:run"), spec, interpreter(mid.clone()));
    Nat { fx, mid, alice: consenting("alice"), bob: consenting("bob") }
}

pub(crate) fn outcome_of(status: StatusCode, text: &str) -> Outcome {
    if status.is_success() {
        return guest::split(text.lines().last().unwrap_or_default());
    }
    // A refusal that ends the verb's frame answers as the whole invocation.
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
    (s("restact_code"), s("detail"))
}

/// The refusal of a change to a member list, which says that the list is changed with a PUT.
fn banned(o: &Outcome) -> bool {
    o.0 == "forbidden" && o.1.contains("PUT")
}

impl Nat {
    async fn run_text(&self, who: &str, path: &str, ops: &str) -> (StatusCode, String) {
        let r = self.fx.call("POST", &format!("/act/{path}:run"), who, Some("text/plain"), ops.as_bytes()).await;
        (r.status, r.text())
    }

    pub(crate) async fn run(&self, who: &str, path: &str, ops: &str) -> Outcome {
        let (status, text) = self.run_text(who, path, ops).await;
        outcome_of(status, &text)
    }

    pub(crate) async fn seed(&self, path: &str, policy: &Value, members: Value) {
        let mut body = members;
        body["$policy"] = policy.clone();
        self.fx.must_put(&self.alice, path, &body.to_string()).await;
    }

    fn prop(&self, path: &str, name: &str) -> Option<Value> {
        self.fx.stored(path).get(name).cloned()
    }

    async fn anonymous(&self, uri: &str) -> StatusCode {
        let req = Request::builder().method("GET").uri(uri).body(Body::empty()).unwrap();
        crate::grants::test_router(&self.fx.st).oneshot(req).await.unwrap().status()
    }

    /// Whether `/mcp`'s `get_object` returns the object to `who`.
    async fn mcp_reads(&self, who: &str, path: &str) -> bool {
        let body = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"get_object","arguments":{"path":path}}});
        let req = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(header::HOST, "localhost")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-11-25")
            .header(header::AUTHORIZATION, format!("Bearer {who}"))
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = crate::build_router(self.fx.st.clone(), Vec::new()).oneshot(req).await.unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        v["result"].is_object() && v["result"]["isError"] != true && v.to_string().contains("marker-note")
    }

    /// Every read path, as `(path name, whether it shows the object)`.
    async fn reads(&self, who: &str, path: &str, prefix: &str) -> Vec<(&'static str, bool)> {
        let fx = &self.fx;
        let is_it = |p: &str| p.trim_start_matches('/') == path;
        let listing = fx.get(who, &format!("/act?prefix={prefix}")).await;
        let listing: Value = serde_json::from_slice(&listing.body).unwrap_or(Value::Null);
        let listed =
            listing["objects"].as_array().is_some_and(|a| a.iter().any(|o| o["path"].as_str().is_some_and(is_it)));
        let (_, rows) = self.run_text(who, &fx.p("q"), &format!("query {prefix}")).await;
        vec![
            ("GET", fx.get(who, &format!("/act/{path}")).await.status == StatusCode::OK),
            ("HEAD", fx.call("HEAD", &format!("/act/{path}"), who, None, b"").await.status == StatusCode::OK),
            ("listing", listed),
            ("object.query", rows.split(';').any(is_it)),
            ("live stream", fx.sse(who, path, Cur::Fresh, "").await.status == StatusCode::OK),
            ("/mcp", self.mcp_reads(who, path).await),
        ]
    }
}

pub(crate) fn none_failed(failed: Vec<String>) {
    assert!(failed.is_empty(), "{} case(s) failed:\n{}", failed.len(), failed.join("\n"));
}

fn unnamed() -> Value {
    json!({ "read": ["public"], "write": ["owner", "sub:bob"], "delete": ["owner"] })
}

/// `unnamed()` with `prop:members` added to `list`; `publish by code` is a `publish` list whose code entry it narrows.
fn naming(list: &str) -> Value {
    let mut rule = unnamed();
    match list {
        "publish" => rule["publish"] = json!(["prop:members"]),
        "publish by code" => rule["publish"] = json!([{ "code": "owner", "principal": "prop:members" }]),
        "list" => rule["list"] = json!(["prop:members"]),
        "create" => {
            rule["inherit"] = json!(true);
            rule["create"] = json!(["prop:members"]);
        }
        _ => rule[list].as_array_mut().unwrap().push(json!("prop:members")),
    }
    rule
}

// ---- matching -------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_text_element_of_a_list_is_admitted_on_every_path_of_an_object_and_below_an_anchor() {
    let mut failed = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let n = native(b.store.clone(), atomic);
            let _scratch = b.scratch(&n.fx.root);
            let listed =
                [("bob, a text element", n.bob.clone()), ("a subject spelled group:team", token("group:team"))];
            let others = [
                ("carol", token("carol")),
                ("a member of the group team", token_with("dave", json!({ "groups": ["team"] }))),
                ("a subject spelled 5", token("5")),
                ("a nested element", token("erin")),
            ];
            let rule = json!({
                "read": ["owner", "prop:members"],
                "write": ["owner", "prop:members"],
                "delete": ["owner", "prop:members"],
            });
            let members = json!(["bob", 5, ["erin"], {"dan": 1}, "group:team"]);
            for inherited in [false, true] {
                let at = format!("[{} atomic={atomic} inherited={inherited}]", b.name);
                // `holder` carries the list and the rule.
                let (object, spare, holder, prefix) = if inherited {
                    let anchor = n.fx.p("folder");
                    let mut rule = rule.clone();
                    rule["inherit"] = json!(true);
                    n.seed(&anchor, &rule, json!({ "members": members })).await;
                    let (object, spare) = (format!("{anchor}/c"), format!("{anchor}/d"));
                    for o in [&object, &spare] {
                        n.fx.must_put(&n.fx.alice, o, r#"{"note":"marker-note"}"#).await;
                    }
                    let prefix = format!("{anchor}/");
                    (object, spare, anchor, prefix)
                } else {
                    let (object, spare) = (n.fx.p("own"), n.fx.p("spare"));
                    for o in [&object, &spare] {
                        n.seed(o, &rule, json!({ "members": members, "note": "marker-note" })).await;
                    }
                    (object.clone(), spare, object, format!("{}/", n.fx.root))
                };
                let uri = format!("/act/{object}");
                for (case, who) in &listed {
                    for (read, shown) in n.reads(who, &object, &prefix).await {
                        if !shown {
                            failed.push(format!("{at} {case}: {read} does not show the object"));
                        }
                    }
                    let w = n.fx.put(who, &object, r#"{"k":"w"}"#).await;
                    if !w.status.is_success() {
                        failed.push(format!("{at} {case}: PUT is {}", w.status));
                    }
                }
                for (case, who) in &others {
                    for (read, shown) in n.reads(who, &object, &prefix).await {
                        if shown {
                            failed.push(format!("{at} {case}: {read} shows the object"));
                        }
                    }
                    let w = n.fx.put(who, &object, r#"{"k":"x"}"#).await;
                    let d = n.fx.call("DELETE", &uri, who, None, b"").await;
                    if w.status.is_success() || d.status.is_success() {
                        failed.push(format!("{at} {case}: PUT {} DELETE {}", w.status, d.status));
                    }
                }
                if n.anonymous(&uri).await.is_success() {
                    failed.push(format!("{at}: an anonymous caller reads"));
                }
                let d = n.fx.call("DELETE", &format!("/act/{spare}"), &n.bob, None, b"").await;
                if !d.status.is_success() {
                    failed.push(format!("{at} a listed subject: DELETE is {}", d.status));
                }
                // Removing a name counts at the next request.
                n.fx.must_put(&n.fx.alice, &holder, r#"{"members":["group:team"]}"#).await;
                if n.fx.put(&n.bob, &object, r#"{"k":"y"}"#).await.status.is_success() {
                    failed.push(format!("{at}: a removed name still writes"));
                }
                for (read, shown) in n.reads(&n.bob, &object, &prefix).await {
                    if shown {
                        failed.push(format!("{at}: a removed name still reads by {read}"));
                    }
                }
            }
        }
    }
    none_failed(failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_property_rule_admits_each_text_element_of_a_list() {
    let mut failed = Vec::new();
    for b in backends() {
        let n = native(b.store.clone(), false);
        let _scratch = b.scratch(&n.fx.root);
        let object = n.fx.p("gated");
        n.seed(&object, &unnamed(), json!({ "members": ["bob", "carol"], "gated": "marker-note" })).await;
        for (who, admitted) in [("bob", true), ("carol", true), ("dave", false)] {
            let r = n.fx.get(&token(who), &format!("/act/{object}")).await;
            if r.status != StatusCode::OK || r.text().contains("marker-note") != admitted {
                failed.push(format!("[{}] {who}: {} {}", b.name, r.status, r.text()));
            }
        }
    }
    none_failed(failed);
}

// ---- the ban --------------------------------------------------------------------------------------

/// Commands on the bound object; `@` is another object.
const ON_A_LIST: [&str; 10] = [
    "set members y",
    "setj members [\"y\"]",
    "setj members []",
    "sub members",
    "rm members",
    "setat @ members y",
    "setatj @ members [\"y\"]",
    "setatj @ members \"y\"",
    "subat @ members",
    "rmat @ members",
];
const WRITING_A_LIST: [&str; 4] =
    ["setj members [\"y\"]", "setj members [1]", "setatj @ members [\"y\"]", "setj members []"];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_native_verb_cannot_change_a_list_that_the_object_policy_names() {
    let mut failed = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let n = native(b.store.clone(), atomic);
            let _scratch = b.scratch(&n.fx.root);
            let tables: [(&str, &[&str], Option<Value>); 3] = [
                ("a stored list", &ON_A_LIST, Some(json!(["v0"]))),
                ("over a string", &WRITING_A_LIST, Some(json!("v0"))),
                ("over nothing", &WRITING_A_LIST, None),
            ];
            let mut i = 0;
            for list in ["read", "list", "write", "delete", "create", "publish", "publish by code"] {
                for (state, ops, stored) in &tables {
                    for op in ops.iter() {
                        for (caller, who) in [("owner", &n.alice), ("editor", &n.bob)] {
                            i += 1;
                            let at = format!("[{} atomic={atomic}] {list} list, {state}, {caller}: {op}", b.name);
                            let target = n.fx.p(&format!("t{i}"));
                            let mut members = json!({ "note": "0" });
                            if let Some(v) = stored {
                                members["members"] = v.clone();
                            }
                            n.seed(&target, &naming(list), members).await;
                            let (bound, control) = if op.contains('@') {
                                (n.fx.p(&format!("h{i}")), format!("setat {target} note ctl"))
                            } else {
                                (target.clone(), "set note ctl".to_string())
                            };
                            let c = n.run(who, &bound, &control).await;
                            assert_eq!(c.0, "ok", "{at}: control, the verb writes another property: {c:?}");
                            let o = n.run(who, &bound, &op.replace('@', &target)).await;
                            if !banned(&o) {
                                failed.push(format!("{at}: {o:?}"));
                            }
                            let now = n.prop(&target, "members");
                            if now != *stored {
                                failed.push(format!("{at}: members is now {now:?}"));
                            }
                        }
                    }
                }
            }
        }
    }
    none_failed(failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_ban_comes_after_the_write_authority_and_before_final() {
    let mut failed = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let n = native(b.store.clone(), atomic);
            let _scratch = b.scratch(&n.fx.root);
            let at = format!("[{} atomic={atomic}]", b.name);

            // A caller who may not write learns nothing about the list.
            let (with_list, with_name) = (n.fx.p("l"), n.fx.p("s"));
            n.seed(&with_list, &naming("read"), json!({ "members": ["v0"] })).await;
            n.seed(&with_name, &naming("read"), json!({ "members": "v0" })).await;
            let eve = token("eve");
            for op in ["set members y", "setj members [\"y\"]", "rm members"] {
                let l = n.run(&eve, &with_list, op).await;
                let s = n.run(&eve, &with_name, op).await;
                let same = l.0 == s.0 && l.1.replace(&with_list, "{p}") == s.1.replace(&with_name, "{p}");
                if !same || l.0 == "ok" || l.1.contains("PUT") {
                    failed.push(format!("{at} a non-writer, {op}: {l:?} on a list, {s:?} on a name"));
                }
            }

            // A writer who may not read is refused as a reader is.
            let unread = n.fx.p("u");
            let rule = json!({ "read": ["owner", "prop:members"], "write": ["owner", "sub:bob"], "delete": ["owner"] });
            n.seed(&unread, &rule, json!({ "members": ["v0"] })).await;
            for op in ["set members y", "setj members [\"y\"]", "rm members"] {
                let o = n.run(&n.bob, &unread, op).await;
                if !banned(&o) {
                    failed.push(format!("{at} a writer without read, {op}: {o:?}"));
                }
            }

            let rule = json!({ "read": ["public", "prop:once"], "write": ["owner"], "delete": ["owner"] });
            let cases = [
                ("a list over a list", json!(["x"]), "setj once [\"y\"]", true),
                ("a name over a list", json!(["x"]), "set once y", true),
                ("a list over a name", json!("x"), "setj once [\"y\"]", true),
                ("a name over a name", json!("x"), "set once y", false),
            ];
            for (i, (case, stored, op, list)) in cases.into_iter().enumerate() {
                let object = n.fx.p(&format!("f{i}"));
                n.seed(&object, &rule, json!({ "once": stored })).await;
                let o = n.run(&n.alice, &object, op).await;
                let right = if list { banned(&o) } else { o.0 == "property-final" };
                if !right {
                    failed.push(format!("{at} final, {case}: {o:?}"));
                }
            }
        }
    }
    none_failed(failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_name_and_a_list_the_object_policy_does_not_name_stay_writable() {
    let mut failed = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let n = native(b.store.clone(), atomic);
            let _scratch = b.scratch(&n.fx.root);
            let named = naming("read");
            let free = unnamed();
            let cases: [(&str, &Value, Option<Value>, &str); 9] = [
                ("a name into nothing", &named, None, "set members y"),
                ("set-subject into nothing", &named, None, "sub members"),
                ("a name over a name", &named, Some(json!("x")), "set members y"),
                ("set-subject over a name", &named, Some(json!("x")), "sub members"),
                ("removing a name", &named, Some(json!("x")), "rm members"),
                ("another property takes a list", &named, Some(json!("x")), "setj other [\"y\"]"),
                ("a list only a property rule names", &free, Some(json!(["v0"])), "setj members [\"y\"]"),
                ("removing such a list", &free, Some(json!(["v0"])), "rm members"),
                ("a name over such a list", &free, Some(json!(["v0"])), "set members y"),
            ];
            for (i, (case, rule, stored, op)) in cases.into_iter().enumerate() {
                for (caller, who) in [("owner", &n.alice), ("editor", &n.bob)] {
                    let object = n.fx.p(&format!("a{i}{caller}"));
                    let mut members = json!({ "note": "0" });
                    if let Some(v) = &stored {
                        members["members"] = v.clone();
                    }
                    n.seed(&object, rule, members).await;
                    let o = n.run(who, &object, op).await;
                    if o.0 != "ok" {
                        failed.push(format!("[{} atomic={atomic}] {case}, {caller}: {o:?}", b.name));
                    }
                }
            }
            // Below an anchor, an object with no `$policy` of its own names no list.
            let anchor = n.fx.p("folder");
            let mut marked = naming("read");
            marked["inherit"] = json!(true);
            n.seed(&anchor, &marked, json!({})).await;
            let child = format!("{anchor}/c");
            n.fx.must_put(&n.fx.alice, &child, r#"{"members":["v0"]}"#).await;
            let o = n.run(&n.alice, &n.fx.p("h"), &format!("setatj {child} members [\"y\"]")).await;
            if o.0 != "ok" || n.prop(&child, "members") != Some(json!(["y"])) {
                failed.push(format!("[{} atomic={atomic}] below an anchor: {o:?}", b.name));
            }
        }
    }
    none_failed(failed);
}

/// The host's default publish list is no object's `$policy`: a list named only there stays writable, and the same entry
/// in the object's own `$policy` closes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_only_the_hosts_default_names_stays_writable() {
    let mut failed = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let n = native_with(b.store.clone(), atomic, "owner,prop:members");
            let _scratch = b.scratch(&n.fx.root);
            for (i, (case, rule, open)) in
                [("the default alone", unnamed(), true), ("the object's own list", naming("publish"), false)]
                    .into_iter()
                    .enumerate()
            {
                for (caller, who) in [("owner", &n.alice), ("editor", &n.bob)] {
                    let object = n.fx.p(&format!("d{i}{caller}"));
                    n.seed(&object, &rule, json!({ "members": ["v0"] })).await;
                    let o = n.run(who, &object, "setj members [\"y\"]").await;
                    let kept = if open { json!(["y"]) } else { json!(["v0"]) };
                    let answered = if open { o.0 == "ok" } else { banned(&o) };
                    if !answered || n.prop(&object, "members") != Some(kept) {
                        failed.push(format!("[{} atomic={atomic}] {case}, {caller}: {o:?}", b.name));
                    }
                }
            }
        }
    }
    none_failed(failed);
}

// ---- the commit -----------------------------------------------------------------------------------

/// What changes between the call and the commit: a new `$policy`, or a new value.
type Change = (Option<Value>, Option<Value>);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_property_that_becomes_a_member_list_before_the_commit_refuses_the_write() {
    let mut failed = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let n = native(b.store.clone(), atomic);
            let _scratch = b.scratch(&n.fx.root);
            let becomes_a_list: Change = (None, Some(json!(["z"])));
            let becomes_named: Change = (Some(naming("read")), None);
            // (case, rule and value at the call, the change, the write, the value kept)
            let cases = [
                (
                    "the value becomes a list",
                    naming("read"),
                    json!("x"),
                    &becomes_a_list,
                    "set members y",
                    json!(["z"]),
                ),
                (
                    "the rule names a stored list",
                    unnamed(),
                    json!(["z"]),
                    &becomes_named,
                    "setj members [\"q\"]",
                    json!(["z"]),
                ),
                ("the rule names a removed list", unnamed(), json!(["z"]), &becomes_named, "rm members", json!(["z"])),
                (
                    "the rule names a written list",
                    unnamed(),
                    json!("x"),
                    &becomes_named,
                    "setj members [\"q\"]",
                    json!("x"),
                ),
            ];
            for (i, (case, rule, stored, change, op, kept)) in cases.into_iter().enumerate() {
                // A write to another object waits for the commit only in atomic mode.
                for foreign in [false, true] {
                    if foreign && !atomic {
                        continue;
                    }
                    for fires in [true, false] {
                        let at = format!("[{} atomic={atomic} foreign={foreign}] {case}", b.name);
                        let target = n.fx.p(&format!("c{i}{foreign}{fires}"));
                        n.seed(&target, &rule, json!({ "members": stored, "note": "0" })).await;
                        let (verb, rest) = op.split_once(' ').unwrap();
                        let on = match verb {
                            "set" => "setat",
                            "setj" => "setatj",
                            "rm" => "rmat",
                            other => panic!("no command writes elsewhere for {other}"),
                        };
                        let (bound, note, write) = if foreign {
                            let note = format!("setat {target} note new");
                            (n.fx.p(&format!("h{i}{fires}")), note, format!("{on} {target} {rest}"))
                        } else {
                            (target.clone(), "set note new".to_string(), op.to_string())
                        };
                        if fires {
                            let (store, path, change) = (n.fx.st.store.clone(), target.clone(), change.clone());
                            *n.mid.lock().unwrap() = Some(Box::new(move || {
                                let mut m = store.get_attrs(&path).unwrap();
                                if let Some(rule) = change.0 {
                                    m.insert("$policy".into(), json!(rule.to_string()));
                                }
                                if let Some(value) = change.1 {
                                    m.insert("members".into(), value);
                                }
                                store.put_attrs(&path, &m).unwrap();
                            }));
                        }
                        let (status, text) = n.run_text(&n.alice, &bound, &format!("{note}\n{write}\npause")).await;
                        assert!(n.mid.lock().unwrap().is_none(), "{at}: the change before the commit ran: {text}");
                        let now = n.prop(&target, "members");
                        if !fires {
                            assert_ne!(now, Some(stored.clone()), "{at}: control, the write commits: {text}");
                            continue;
                        }
                        if status != StatusCode::FORBIDDEN {
                            failed.push(format!("{at}: the call answers {status} {text}"));
                        }
                        if now.as_ref() != Some(&kept) {
                            failed.push(format!("{at}: members is now {now:?}, answer {text}"));
                        }
                        if n.prop(&target, "note") != Some(json!("0")) {
                            failed.push(format!("{at}: the set was not dropped whole, answer {text}"));
                        }
                    }
                }
            }
        }
    }
    none_failed(failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_final_list_set_before_the_commit_answers_property_final() {
    for b in backends() {
        for atomic in [false, true] {
            let n = native(b.store.clone(), atomic);
            let _scratch = b.scratch(&n.fx.root);
            let at = format!("[{} atomic={atomic}]", b.name);
            let target = n.fx.p("final");
            let rule = json!({ "read": ["public", "prop:once"], "write": ["owner"], "delete": ["owner"] });
            n.seed(&target, &rule, json!({ "note": "0" })).await;
            let (store, path) = (n.fx.st.store.clone(), target.clone());
            *n.mid.lock().unwrap() = Some(Box::new(move || {
                let mut m = store.get_attrs(&path).unwrap();
                m.insert("once".into(), json!(["z"]));
                store.put_attrs(&path, &m).unwrap();
            }));
            let (status, text) = n.run_text(&n.alice, &target, "set note new\nset once y\npause").await;
            assert!(n.mid.lock().unwrap().is_none(), "{at}: the change ran: {text}");
            assert!(!status.is_success() && text.contains("property-final"), "{at}: {status} {text}");
            assert_eq!(n.prop(&target, "once"), Some(json!(["z"])), "{at}");
            assert_eq!(n.prop(&target, "note"), Some(json!("0")), "{at}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_of_an_object_without_an_owner_is_not_changed_by_a_verb() {
    let mut failed = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let n = native(b.store.clone(), atomic);
            let _scratch = b.scratch(&n.fx.root);
            for (i, op) in ["set members y", "setj members [\"y\"]", "rm members"].into_iter().enumerate() {
                for (caller, who) in [("bob", &n.bob), ("alice", &n.alice)] {
                    let target = n.fx.p(&format!("o{i}{caller}"));
                    let rule = json!({ "read": ["public", "prop:members"], "write": ["sub:bob"], "delete": [] });
                    let row = json!({ "$policy": rule.to_string(), "members": ["v0"] });
                    n.fx.st.store.put_attrs(&target, &serde_json::from_value(row).unwrap()).unwrap();
                    if caller == "bob" {
                        let c = n.run(who, &target, "set note new").await;
                        assert_eq!(c.0, "ok", "[{} atomic={atomic}] control, bob writes: {c:?}", b.name);
                    }
                    let o = n.run(who, &target, op).await;
                    let now = n.prop(&target, "members");
                    if o.0 == "ok" || (caller == "bob" && !banned(&o)) || now != Some(json!(["v0"])) {
                        failed.push(format!("[{} atomic={atomic}] {caller}, {op}: {o:?}, now {now:?}", b.name));
                    }
                }
            }
        }
    }
    none_failed(failed);
}

// ---- replay ---------------------------------------------------------------------------------------

/// The owner and the members read; only the owner writes.
fn members_read() -> Value {
    json!({ "read": ["owner", "prop:members"], "write": ["owner"], "delete": ["owner"] })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_list_ends_replay() {
    for b in backends() {
        let fx = Fx::on(b.store.clone(), false);
        let _scratch = b.scratch(&fx.root);
        let object = fx.p("replayed");
        let first = json!({ "members": ["carol"], "$policy": members_read() });
        fx.must_put(&fx.alice, &object, &first.to_string()).await;
        for (i, after) in [json!(["carol", "bob"]), json!(["bob", "dave"])].into_iter().enumerate() {
            let n = format!("{} change {i}", b.name);
            let (old, new) = (format!("old{i}"), format!("new{i}"));
            let seen = fx.publish(&object, &format!("seen{i}"));
            fx.publish(&object, &old);
            fx.must_put(&fx.alice, &object, &json!({ "members": after }).to_string()).await;
            let floor = fx.mark(&object).unwrap_or_else(|| panic!("[{n}] a mark")).1;
            fx.publish(&object, &new);
            let s = fx.sse(&fx.bob, &object, Cur::After(seen), &new).await;
            assert_resume_withholds(&n, &s, &[&old], &new, floor);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_name_of_a_list_reads_the_events_of_the_deleted_object() {
    let mut failed = Vec::new();
    for b in backends() {
        let fx = Fx::on(b.store.clone(), false);
        let _scratch = b.scratch(&fx.root);
        let object = fx.p("deleted");
        let body = json!({ "members": ["bob", "carol"], "$policy": members_read() });
        fx.must_put(&fx.alice, &object, &body.to_string()).await;
        // Keeps one row under the scratch tag, which its cleanup requires.
        fx.must_put(&fx.alice, &fx.p("kept"), "{}").await;
        let mut tap = fx.st.event_bus.tap_subscribe();
        let d = fx.call("DELETE", &format!("/act/{object}"), &fx.alice, None, b"").await;
        assert!(d.status.is_success(), "[{}] DELETE: {} {}", b.name, d.status, d.text());
        let set = std::iter::from_fn(|| tap.try_recv().ok())
            .find(|e| e.name == "onDelete" && e.topic == object)
            .and_then(|e| e.pre_delete_read.clone())
            .unwrap_or_else(|| panic!("[{}] an onDelete with its read set", b.name));
        for (who, admitted) in [("alice", true), ("bob", true), ("carol", true), ("eve", false)] {
            let p = crate::auth::Principal { subject: Some(who.to_string()), ..Default::default() };
            if set.admits(&p) != admitted {
                failed.push(format!("[{}] {who}: {set:?}", b.name));
            }
        }
    }
    none_failed(failed);
}

// ---- from a guest ---------------------------------------------------------------------------------

/// The remove cells need their own probe; `None` skips them.
fn remove_probe() -> Option<Vec<u8>> {
    let rel = "../examples/obj-remove-probe/target/wasm32-wasip1/release/obj_remove_probe.wasm";
    let b = std::fs::read(guest::root_path(rel)).ok();
    if b.is_none() {
        crate::tests::require_artifact::missing(
            crate::tests::require_artifact::Artifact::Demo,
            "obj_remove_probe.wasm",
        );
    }
    b
}

/// Deploys the remove probe as `{id}:rmv`; `false` when it is not built.
pub(crate) async fn deploy_remove(fx: &guest::Fx, name: &str) -> bool {
    let Some(wasm) = remove_probe() else { return false };
    let q = format!("modules?verb={}/{{id}}:rmv&kind=action&exec=public&object=allow&wall_ms=30000", fx.root);
    let r = fx.call("POST", &q, Some(&fx.alice), Some("application/wasm"), wasm).await;
    assert_eq!(r.status, StatusCode::CREATED, "[{name}] deploy the remove probe: {}", r.text);
    true
}

/// `(verb, command)` on the bound object `&`; `@` is another one.
const GUEST_ON_A_LIST: [(&str, &str); 9] = [
    ("run", "set members y"),
    ("run", "setj members [\"y\"]"),
    ("run", "setsubject members"),
    ("run", "cas & members \"y\" j:[\"v0\"]"),
    ("run", "setat @ members y"),
    ("run", "setatj @ members [\"y\"]"),
    ("run", "setsubjectat @ members"),
    ("rmv", "rm members"),
    ("rmv", "rmat @ members"),
];
const GUEST_WRITING_A_LIST: [(&str, &str); 3] =
    [("run", "setj members [\"y\"]"), ("run", "setatj @ members [\"y\"]"), ("run", "cas & members [\"y\"] t:v0")];

/// What `members` holds before the call, the operations as (verb, input), and that stored value.
type Table<'a> = (&'a str, &'a [(&'a str, &'a str)], Value);

async fn guest_cells(process: bool) {
    let (Some(probe), Some(runner)) = (guest::have_probe(), guest::have_runner()) else { return };
    // A worker inherits the database URL and would open the database in place of the fixture's store.
    if process && std::env::var_os("RESTACT_DATABASE_URL").is_some() {
        eprintln!("  (skip) process isolation with RESTACT_DATABASE_URL set");
        return;
    }
    let mut failed = Vec::new();
    for atomic in [false, true] {
        let cfg = guest::Cfg { atomic, ..Default::default() };
        for (name, fx) in guest::lanes(&probe, &runner, process, cfg).await {
            let removes = deploy_remove(&fx, &name).await;
            let writers = json!(["owner", format!("sub:{}", fx.bob_s)]);
            let rule = json!({ "read": ["public", "prop:members"], "write": writers, "delete": ["owner"] }).to_string();
            let tables: [Table; 2] = [
                ("a stored list", &GUEST_ON_A_LIST, json!(["v0"])),
                ("a written list", &GUEST_WRITING_A_LIST, json!("v0")),
            ];
            let mut i = 0;
            for (state, ops, stored) in &tables {
                for (verb, op) in ops.iter() {
                    // `set-at-if` is refused outright in atomic mode.
                    if (atomic && op.starts_with("cas")) || (*verb == "rmv" && !removes) {
                        continue;
                    }
                    for (caller, who) in [("owner", &fx.alice), ("editor", &fx.bob)] {
                        i += 1;
                        let at = format!("[{name}] {state}, {caller}: {op}");
                        let target = fx.p(&format!("t{i}"));
                        fx.seed(&target, &rule, json!({ "members": stored, "note": "0" })).await;
                        let (bound, control) = if op.contains('@') {
                            (fx.p(&format!("h{i}")), format!("setat {target} note ctl"))
                        } else {
                            (target.clone(), "set note ctl".to_string())
                        };
                        let c = fx.run(Some(who), "run", &bound, &control).await;
                        assert_eq!(c, ["ok"], "{at}: control, the verb writes another property");
                        let op = op.replace(['@', '&'], &target);
                        let r = if *verb == "rmv" {
                            let path = format!("{bound}:rmv");
                            fx.call("POST", &path, Some(who), Some("text/plain"), op.into_bytes()).await
                        } else {
                            fx.run_raw(Some(who), verb, &bound, &op).await
                        };
                        let o = outcome_of(r.status, &r.text);
                        if !banned(&o) {
                            failed.push(format!("{at}: {o:?}"));
                        }
                        let now = fx.attrs(&target).get("members").cloned();
                        if now.as_ref() != Some(stored) {
                            failed.push(format!("{at}: members is now {now:?}"));
                        }
                    }
                }
            }
            // `set-at-if` first asks who may read: a non-reader gets no answer about the list.
            if !atomic {
                let target = fx.p("hidden");
                let hidden = json!({ "read": ["owner", "prop:members"], "write": writers }).to_string();
                fx.seed(&target, &hidden, json!({ "members": ["v0"] })).await;
                let op = format!("cas {target} members \"y\" j:[\"other\"]");
                // The right value is answered as a wrong one.
                for op in [op.clone(), op.replace("other", "v0")] {
                    let r = fx.run_raw(Some(&fx.bob), "run", &target, &op).await;
                    let o = outcome_of(r.status, &r.text);
                    let now = fx.attrs(&target).get("members").cloned();
                    if o.0 != "precondition-failed" || now != Some(json!(["v0"])) {
                        failed.push(format!("[{name}] set-at-if by a non-reader, {op}: {o:?}, now {now:?}"));
                    }
                }
                let r = fx.run_raw(Some(&fx.alice), "run", &target, &op.replace("other", "v0")).await;
                let o = outcome_of(r.status, &r.text);
                if !banned(&o) {
                    failed.push(format!("[{name}] set-at-if by a reader: {o:?}"));
                }
            }
        }
    }
    none_failed(failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guest_cannot_change_a_list_that_the_object_policy_names() {
    guest_cells(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guest_under_process_isolation_cannot_change_such_a_list() {
    guest_cells(true).await;
}
