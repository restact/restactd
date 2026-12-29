//! A `$policy` handed to the write core (`RouteExecutor::object_put`, an embedder's route) meets the data
//! plane's rule: an invalid one is `invalid-input` and nothing is stored, a valid one is stored canonical.

use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::ancestry_guard::CreateOrigin;
use crate::auth::Principal;
use crate::executors::Executor;
use crate::store::{Attrs, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, call, code, uniq};
use crate::tests::secret_seal_tests::who;
use crate::wasm_exec::WasmtimeExecutor;

/// A token holding U+0000 as a JSON escape, which the text's own bytes do not show.
const ESCAPED_NUL: &str = r#"{"read":["sub:a\u0000"]}"#;

const SHAPE: &str = "'$policy' must be an object with read/write/delete arrays of subject tokens";

/// The refused policy texts, each with the part of the data plane's detail that names the fault.
const REFUSED: [(&str, &str, &str); 10] = [
    ("empty array", "[]", SHAPE),
    ("positional array", r#"[["sub:alice"]]"#, SHAPE),
    ("escaped NUL", ESCAPED_NUL, "U+0000"),
    ("unknown member", r#"{"read":["owner"],"deny":["sub:x"]}"#, "unknown member 'deny'"),
    ("bad shape", r#"{"read":"public"}"#, "read/write/delete arrays"),
    ("not an object", r#""public""#, "read/write/delete arrays"),
    ("unknown matcher", r#"{"read":["everybody"]}"#, "unrecognized subject matcher"),
    ("repeated member", r#"{"read":["owner"],"read":["public"]}"#, "duplicate member name"),
    ("not JSON", "{not json", "read/write/delete arrays"),
    ("empty", "", "read/write/delete arrays"),
];

/// One store and one executor backend, as a custom route sees them.
struct Rig {
    name: String,
    store: Arc<FaultStore>,
    exec: Arc<dyn Executor>,
    state: Arc<crate::AppState>,
    route: crate::RouteExecutor,
    tag: String,
}

fn each_rig(run: impl Fn(&Rig)) {
    for b in backends() {
        for process in [false, true] {
            let tag = uniq("pc");
            let _scratch = b.scratch(&tag);
            let store = FaultStore::new(b.store.clone());
            let inner = WasmtimeExecutor::new(store.clone() as Arc<dyn Store>).expect("executor");
            let exec: Arc<dyn Executor> = if process {
                let mut pe = crate::process_exec::ProcessExecutor::new(inner, None).expect("process executor");
                pe.set_confinement(None);
                Arc::new(pe)
            } else {
                Arc::new(inner)
            };
            let state = crate::tests::http_tests::mk_state(exec.clone(), None, Default::default());
            let route = crate::RouteExecutor::new(&state, Principal::anonymous());
            run(&Rig { name: format!("{} process={process}", b.name), store, exec, state, route, tag });
        }
    }
}

fn policy(text: &str) -> Attrs {
    Attrs::from([("$policy".to_string(), text.into()), ("note".to_string(), "n".into())])
}

impl Rig {
    fn stored(&self, path: &str) -> Attrs {
        self.store.get_attrs(path).expect("read")
    }

    /// An object of alice's that only she can read or write.
    fn private_object(&self) -> String {
        let path = format!("{}/private", self.tag);
        let own = policy(r#"{"read":["owner"],"write":["owner"]}"#);
        self.route.object_put(&path, &who("alice"), own).expect("seed");
        path
    }
}

#[test]
fn an_invalid_policy_is_invalid_input_and_stores_nothing() {
    each_rig(|r| {
        let existing = r.private_object();
        let before = r.stored(&existing);
        let fresh = format!("{}/new", r.tag);
        for (case, text, fault) in REFUSED {
            for path in [&fresh, &existing] {
                let got = r.route.object_put(path, &who("alice"), policy(text));
                let at = format!("[{}] {case} at {path}", r.name);
                let err = got.expect_err(&at);
                assert_eq!(err.code, "invalid-input", "{at}: {err:?}");
                assert!(err.message.contains(fault), "{at}: {err:?}");
            }
            assert!(r.stored(&fresh).is_empty(), "[{}] {case}: nothing is created", r.name);
            assert_eq!(r.stored(&existing), before, "[{}] {case}: the object is unchanged", r.name);
        }
    });
}

#[test]
fn an_invalid_policy_is_refused_before_any_store_read() {
    each_rig(|r| {
        let existing = r.private_object();
        let fresh = format!("{}/new", r.tag);
        let reads = r.store.get_attrs_log().len();
        for (case, text, _) in REFUSED {
            let [a, b] = [&existing, &fresh].map(|p| {
                let e = r.route.object_put(p, &who("mallory"), policy(text)).expect_err(case);
                (e.code, e.message)
            });
            assert_eq!(a, b, "[{}] {case}: an unreadable object and an absent path answer alike", r.name);
            assert_eq!(a.0, "invalid-input", "[{}] {case}", r.name);
        }
        assert_eq!(r.store.get_attrs_log().len(), reads, "[{}] no object is read", r.name);
    });
}

#[test]
fn a_valid_policy_is_stored_canonical() {
    each_rig(|r| {
        let path = format!("{}/canon", r.tag);
        let loose = r#"{ "inherit": false, "write": ["owner"], "read": ["sub:alice"] }"#;
        r.route.object_put(&path, &who("alice"), policy(loose)).expect("create");
        let want = r#"{"read":["sub:alice"],"write":["owner"]}"#;
        assert_eq!(r.stored(&path).get("$policy").and_then(|v| v.as_str()), Some(want), "[{}]", r.name);
        r.route.object_put(&path, &who("alice"), policy(r#"{"read":["public"],"inherit":["read"]}"#)).expect("update");
        let want = r#"{"read":["public"],"inherit":["read"]}"#;
        assert_eq!(r.stored(&path).get("$policy").and_then(|v| v.as_str()), Some(want), "[{}]", r.name);
    });
}

#[test]
fn an_object_valued_policy_is_still_refused_as_not_a_string() {
    each_rig(|r| {
        // Keeps one row under the scratch tag, which its cleanup requires.
        r.private_object();
        let path = format!("{}/object-value", r.tag);
        let incoming = Attrs::from([("$policy".to_string(), serde_json::json!({ "read": ["public"] }))]);
        let err = r.route.object_put(&path, &who("alice"), incoming).expect_err("an object value");
        assert_eq!((err.code.as_str(), err.message.as_str()), ("invalid-input", "'$policy' must be a string"));
        assert!(r.stored(&path).is_empty(), "[{}]", r.name);
    });
}

/// The origin and conditional entries share the core: the rule answers before the precondition.
#[test]
fn an_invalid_policy_is_refused_on_the_origin_and_conditional_writes() {
    each_rig(|r| {
        let existing = r.private_object();
        let before = r.stored(&existing);
        let alice = who("alice");
        let bad = || policy(r#"{"read":["everybody"]}"#);
        let stale = crate::Preconditions::if_match_value("\"stale\"");
        let conditional = r.exec.object_put(&existing, &alice, bad(), Some(stale));
        let removals = BTreeSet::from(["note".to_string()]);
        let origin = r.exec.object_put_origin(&existing, &alice, bad(), removals, None, CreateOrigin::REQUEST);
        for (what, got) in [("If-Match", conditional), ("origin", origin)] {
            let e = got.expect_err(what);
            assert!(e.to_string().starts_with("invalid-input: "), "[{}] {what}: {e}", r.name);
        }
        assert_eq!(r.stored(&existing), before, "[{}]", r.name);
    });
}

#[test]
fn an_escaped_nul_is_refused_as_the_data_plane_refuses_it() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    each_rig(|r| {
        // Keeps one row under the scratch tag, which its cleanup requires.
        r.private_object();
        let path = format!("{}/nul", r.tag);
        let body =
            serde_json::json!({ "$policy": serde_json::from_str::<serde_json::Value>(ESCAPED_NUL).expect("json") });
        let put = rt.block_on(call(&r.state, "PUT", &format!("/act/{path}"), None, Some(body)));
        assert_eq!((put.status.as_u16(), code(&put)), (400, "invalid-input"), "[{}] {}", r.name, put.text);
        let route = r.route.object_put(&path, &who("alice"), policy(ESCAPED_NUL)).expect_err("the route");
        assert_eq!(route.code, code(&put), "[{}] {route:?}", r.name);
        for detail in [put.text.as_str(), route.message.as_str()] {
            assert!(detail.contains("U+0000 is not allowed"), "[{}] {detail}", r.name);
        }
        assert!(r.stored(&path).is_empty(), "[{}]", r.name);
    });
}

/// serde reads a struct from an array by position, so only an object is a policy.
#[test]
fn an_array_policy_is_refused_on_the_data_plane() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    each_rig(|r| {
        let put =
            |path: &str, body: Value| rt.block_on(call(&r.state, "PUT", &format!("/act/{path}"), None, Some(body)));
        let existing = format!("{}/open", r.tag);
        assert!(put(&existing, json!({ "note": "n" })).status.is_success(), "[{}] seed", r.name);
        let before = r.stored(&existing);
        let fresh = format!("{}/new", r.tag);
        for text in ["[]", r#"[["sub:alice"]]"#] {
            let policy: Value = serde_json::from_str(text).expect("json");
            for path in [&fresh, &existing] {
                let got = put(path, json!({ "$policy": policy.clone(), "note": "m" }));
                let at = format!("[{}] {text} at {path}: {}", r.name, got.text);
                assert_eq!((got.status.as_u16(), code(&got)), (400, "invalid-input"), "{at}");
                assert!(got.text.contains(SHAPE), "{at}");
            }
            assert!(r.stored(&fresh).is_empty(), "[{}] {text}: nothing is created", r.name);
            assert_eq!(r.stored(&existing), before, "[{}] {text}: the object is unchanged", r.name);
        }
    });
}

#[test]
fn an_empty_policy_is_refused_and_null_removes_one() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    each_rig(|r| {
        let put =
            |path: &str, body: Value| rt.block_on(call(&r.state, "PUT", &format!("/act/{path}"), None, Some(body)));
        let path = format!("{}/plane", r.tag);
        let refused = put(&path, json!({ "$policy": {}, "note": "n" }));
        assert_eq!((refused.status.as_u16(), code(&refused)), (400, "invalid-input"), "[{}]", r.name);
        assert!(r.stored(&path).is_empty(), "[{}] nothing is stored", r.name);
        let public = json!({ "$policy": { "read": ["public"] }, "note": "n" });
        assert!(put(&path, public).status.is_success(), "[{}]", r.name);
        let stored = r#"{"read":["public"]}"#;
        assert_eq!(r.stored(&path).get("$policy").and_then(|v| v.as_str()), Some(stored), "[{}]", r.name);
        assert!(put(&path, json!({ "$policy": null })).status.is_success(), "[{}] null removes", r.name);
        assert_eq!(r.stored(&path).get("$policy"), None, "[{}]", r.name);
        let path = format!("{}/route", r.tag);
        let err = r.route.object_put(&path, &who("alice"), policy("{}")).expect_err("an empty object");
        assert_eq!(err.code, "invalid-input", "[{}] {err:?}", r.name);
        assert!(err.message.contains("read"), "[{}] {err:?}", r.name);
        assert!(r.stored(&path).is_empty(), "[{}] nothing is stored", r.name);
        let null = Attrs::from([("$policy".to_string(), Value::Null)]);
        let err = r.route.object_put(&path, &who("alice"), null).expect_err("a null value");
        assert_eq!(err.message, "'$policy' must be a string", "[{}]", r.name);
    });
}

#[test]
fn a_faulty_list_is_refused_by_the_write_core_and_stores_nothing() {
    each_rig(|r| {
        let existing = r.private_object();
        let before = r.stored(&existing);
        let mut failed = Vec::new();
        for (i, (case, rule, member)) in crate::tests::policy_list_tests::faults().into_iter().enumerate() {
            let fresh = format!("{}/new{i}", r.tag);
            for path in [&fresh, &existing] {
                match r.route.object_put(path, &who("alice"), policy(&rule.to_string())) {
                    Err(e) if e.code == "invalid-input" && e.message.contains(member) => {}
                    Err(e) => failed.push(format!("{case}: {e:?}")),
                    Ok(_) => failed.push(format!("{case} at {path}: stored")),
                }
            }
            if !r.stored(&fresh).is_empty() {
                failed.push(format!("{case}: created"));
            }
            if r.stored(&existing) != before {
                failed.push(format!("{case}: changed"));
                r.store.put_attrs(&existing, &before).expect("restore");
            }
        }
        assert!(failed.is_empty(), "[{}] {}", r.name, failed.join("\n"));
    });
}
