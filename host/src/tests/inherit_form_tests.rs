//! The forms of `$policy.inherit` a write may carry: `false`, `["read"]`, and `true` where the host applies folder
//! rules. Any other is refused whole, so no record holds a rule the host does not apply.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::auth::Principal;
use crate::executors::Executor;
use crate::store::{Attrs, Store};
use crate::tests::grants_tests::backends;
use crate::tests::replay_floor_tests::{Fx, Resp};
use crate::tests::secrets_rig::{record, rig_with, secret_req, send, who, Opts};
use crate::wasm_exec::WasmtimeExecutor;

/// The names a refusal of `true` on a host without folder rules carries.
const TRUE_OFF_NAMES: [&str; 2] = ["RESTACT_POLICY_INHERITANCE", r#"["read"]"#];

/// One executor over `store`; `process` selects the process-isolation backend's parent.
fn fx_on(store: Arc<dyn Store>, process: bool, inherit: bool) -> Fx {
    let mut inner = WasmtimeExecutor::new(store.clone()).expect("executor");
    inner.set_policy_inheritance(inherit);
    let bus = inner.event_bus();
    let exec: Arc<dyn Executor> = if process {
        let mut pe = crate::process_exec::ProcessExecutor::new(inner, None).expect("process executor");
        pe.set_confinement(None);
        Arc::new(pe)
    } else {
        Arc::new(inner)
    };
    Fx::over(store, exec, bus, inherit)
}

fn body_of(r: &Resp) -> Value {
    serde_json::from_slice(&r.body).unwrap_or(Value::Null)
}

fn none_failed(failed: Vec<String>) {
    assert!(failed.is_empty(), "{} case(s) failed:\n{}", failed.len(), failed.join("\n"));
}

/// The stored `$policy`, `null` when there is none.
fn policy_of(fx: &Fx, path: &str) -> Value {
    fx.stored(path)
        .get("$policy")
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null)
}

enum Want {
    /// Accepted, with this `inherit` member stored (`null`: left out).
    Stored(Value),
    /// `400 invalid-input`, the detail holding each of these.
    Refused(&'static [&'static str]),
}

fn forms(rules_on: bool) -> Vec<(Value, Want)> {
    let mut out = vec![
        (json!(false), Want::Stored(Value::Null)),
        (json!(["read"]), Want::Stored(json!(["read"]))),
        (json!(true), if rules_on { Want::Stored(json!(true)) } else { Want::Refused(&TRUE_OFF_NAMES) }),
    ];
    let never = [
        json!([]),
        json!(["write"]),
        json!(["read", "write"]),
        json!(["read", "read"]),
        json!("read"),
        json!(1),
        json!(null),
        json!({}),
    ];
    out.extend(never.into_iter().map(|f| (f, Want::Refused(&[]))));
    out
}

/// A write through the write core, as an embedder's route makes it: the refusal as `code` and detail.
fn core_put(fx: &Fx, path: &str, body: &Value) -> Result<(), (String, String)> {
    let route = crate::RouteExecutor::new(&fx.st, Principal::anonymous());
    let incoming: Attrs = body
        .as_object()
        .expect("an object")
        .iter()
        .map(|(k, v)| {
            let v = if k == "$policy" { Value::from(v.to_string()) } else { v.clone() };
            (k.clone(), v)
        })
        .collect();
    tokio::task::block_in_place(|| route.object_put(path, &who("alice"), incoming))
        .map(|_| ())
        .map_err(|e| (e.code, e.message))
}

#[derive(Clone, Copy, PartialEq)]
enum Door {
    Put,
    Core,
}

/// One write of `body` to `path` through `door`, judged against `want`; a refused write must leave the record as it
/// was.
async fn judge(fx: &Fx, door: Door, path: &str, body: &Value, want: &Want, at: &str, failed: &mut Vec<String>) {
    let before = fx.stored(path);
    let ok = if before.is_empty() { StatusCode::CREATED } else { StatusCode::NO_CONTENT };
    // `Ok`: the write was taken. `Err`: the code and detail of a `400`; any other status is its own code.
    let (answer, shown) = match door {
        Door::Put => {
            let r = fx.put(&fx.alice, path, &body.to_string()).await;
            let v = body_of(&r);
            let text = |k: &str| v[k].as_str().unwrap_or_default().to_string();
            let answer = if r.status == ok {
                Ok(())
            } else if r.status == StatusCode::BAD_REQUEST {
                Err((text("restact_code"), text("detail")))
            } else {
                Err((r.status.to_string(), r.text()))
            };
            (answer, format!("{} {}", r.status, r.text()))
        }
        Door::Core => {
            let answer = core_put(fx, path, body);
            let shown = format!("{answer:?}");
            (answer, shown)
        }
    };
    match want {
        Want::Stored(inherit) => {
            if answer.is_err() {
                failed.push(format!("{at}: refused: {shown}"));
            } else if policy_of(fx, path)["inherit"] != *inherit || policy_of(fx, path)["read"] != json!(["public"]) {
                failed.push(format!("{at}: stored {}", policy_of(fx, path)));
            }
        }
        Want::Refused(names) => {
            match &answer {
                Err((code, detail)) if code == "invalid-input" && names.iter().all(|n| detail.contains(n)) => {}
                _ => failed.push(format!("{at}: {shown}")),
            }
            if fx.stored(path) != before {
                failed.push(format!("{at}: the record changed"));
                if before.is_empty() {
                    fx.st.store.delete_attrs(path).expect("restore");
                } else {
                    fx.st.store.put_attrs(path, &before).expect("restore");
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_form_of_inherit_is_stored_or_refused_whole() {
    let mut failed = Vec::new();
    for b in backends() {
        for process in [false, true] {
            for rules_on in [false, true] {
                let fx = fx_on(b.store.clone(), process, rules_on);
                let _scratch = b.scratch(&fx.root);
                let at = format!("[{} process={process} folder-rules={rules_on}]", b.name);
                // Controls: both doors create and replace in this fixture.
                for (door, name) in [(Door::Put, "control-put"), (Door::Core, "control-core")] {
                    let path = fx.p(name);
                    for note in ["one", "two"] {
                        let body = json!({ "note": note, "$policy": { "read": ["public"] } });
                        let mut broke = Vec::new();
                        judge(&fx, door, &path, &body, &Want::Stored(Value::Null), &at, &mut broke).await;
                        assert!(broke.is_empty(), "control: {broke:?}");
                    }
                }
                for (i, (form, want)) in forms(rules_on).into_iter().enumerate() {
                    let body = json!({ "k": "changed", "$policy": { "read": ["public"], "inherit": form } });
                    for (door, name) in [(Door::Put, "put"), (Door::Core, "core")] {
                        let fresh = fx.p(&format!("{name}-new{i}"));
                        let existing = fx.p(&format!("{name}-kept{i}"));
                        fx.must_put(&fx.alice, &existing, r#"{"k":"v","$policy":{"read":["public"]}}"#).await;
                        for (how, path) in [("creating", &fresh), ("replacing", &existing)] {
                            let at = format!("{at} inherit={form}, {name} {how}");
                            judge(&fx, door, path, &body, &want, &at, &mut failed).await;
                        }
                    }
                    // A bare object has no merge patch of its own: `PATCH` is for a deployed accessor.
                    let patched = fx.p(&format!("patched{i}"));
                    fx.must_put(&fx.alice, &patched, r#"{"k":"v"}"#).await;
                    let before = fx.stored(&patched);
                    let uri = format!("/act/{patched}");
                    let ctype = Some("application/merge-patch+json");
                    let r = fx.call("PATCH", &uri, &fx.alice, ctype, body.to_string().as_bytes()).await;
                    if r.status != StatusCode::METHOD_NOT_ALLOWED || fx.stored(&patched) != before {
                        failed.push(format!("{at} inherit={form}, PATCH: {} {}", r.status, r.text()));
                    }
                }
            }
        }
    }
    none_failed(failed);
}

/// Below a folder rule, `["read"]` would never decide anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handing_down_read_below_a_folder_rule_is_refused() {
    let mut failed = Vec::new();
    let plain = json!({ "note": "n", "$policy": { "read": ["public"] } });
    let hand_down = json!({ "note": "n", "$policy": { "read": ["public"], "inherit": ["read"] } });
    let taken = Want::Stored(json!(["read"]));
    let refused = Want::Refused(&[]);
    for b in backends() {
        for process in [false, true] {
            let at = format!("[{} process={process}]", b.name);
            let on = fx_on(b.store.clone(), process, true);
            let off = fx_on(b.store.clone(), process, false);
            let _scratch = b.scratch(&on.root);
            let anchor = on.p("a");
            let rule = json!({ "$policy": { "inherit": true, "read": ["public"], "write": ["owner"] } });
            on.must_put(&on.alice, &anchor, &rule.to_string()).await;
            on.must_put(&on.alice, &on.p("a/mid"), r#"{"k":"v"}"#).await;
            let free = on.p("free");
            judge(&on, Door::Put, &free, &hand_down, &taken, &format!("{at} no anchor above"), &mut failed).await;

            for (depth, under) in [("one level", "a"), ("two levels", "a/mid")] {
                for (door, name) in [(Door::Put, "put"), (Door::Core, "core")] {
                    let kept = on.p(&format!("{under}/{name}-kept"));
                    let fresh = on.p(&format!("{under}/{name}-new"));
                    // Control: a rule of its own is taken here.
                    let mut broke = Vec::new();
                    judge(&on, door, &kept, &plain, &Want::Stored(Value::Null), &at, &mut broke).await;
                    assert!(broke.is_empty(), "control: {broke:?}");
                    for (how, path) in [("creating", &fresh), ("replacing", &kept)] {
                        let at = format!("{at} {depth} below, {name} {how}");
                        judge(&on, door, path, &hand_down, &refused, &at, &mut failed).await;
                    }
                    // The same stored anchor, on a host that does not apply it.
                    for (how, path) in [("creating", &fresh), ("replacing", &kept)] {
                        let at = format!("{at} {depth} below, folder rules off, {name} {how}");
                        judge(&off, door, path, &hand_down, &taken, &at, &mut failed).await;
                    }
                }
            }
        }
    }
    none_failed(failed);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_secret_takes_no_inherit_list_with_folder_rules_on_or_off() {
    const NAME: &str = "ws/1/db";
    let lists = json!({ "read": ["owner"], "write": ["owner"], "delete": ["owner"] });
    let with = |inherit: Value| {
        let mut policy = lists.clone();
        policy["inherit"] = inherit;
        json!({ "$policy": policy })
    };
    let mut failed = Vec::new();
    for governed in [false, true] {
        for existing in [false, true] {
            let r = rig_with(Opts { governed, ..Default::default() }, |_| {});
            if existing {
                let res = send(&r, secret_req(NAME, json!({ "value": "seed" }))).await;
                assert_eq!(res.status, StatusCode::CREATED, "seed: {}", res.text);
            }
            let before = record(&r, NAME);
            let puts = r.vault.calls("put");
            for inherit in [json!(true), json!(["read"])] {
                let at = format!("folder rules={governed} existing={existing} inherit={inherit}");
                let mut body = with(inherit);
                body["value"] = json!("next");
                let res = send(&r, secret_req(NAME, body)).await;
                if res.status != StatusCode::BAD_REQUEST
                    || res.code() != "invalid-input"
                    || !res.detail().contains("inherit")
                {
                    failed.push(format!("{at}: {} {}", res.status, res.text));
                }
                if record(&r, NAME) != before || r.vault.calls("put") != puts {
                    failed.push(format!("{at}: the refused write left something behind"));
                }
            }
            for body in [json!({ "$policy": lists }), with(json!(false))] {
                let res = send(&r, secret_req(NAME, body)).await;
                assert!(res.status.is_success(), "control: {}", res.text);
            }
        }
    }
    none_failed(failed);
}

/// A record stored while folder rules were on, then served by a host with them off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_leftover_marker_governs_nothing_and_its_owner_can_drop_it() {
    let mut failed = Vec::new();
    let marked = r#"{"read":["public"],"write":["owner"],"delete":["owner"],"inherit":true}"#;
    for b in backends() {
        for process in [false, true] {
            let at = format!("[{} process={process}]", b.name);
            let on = fx_on(b.store.clone(), process, true);
            let off = fx_on(b.store.clone(), process, false);
            let _scratch = b.scratch(&off.root);
            let folder = off.p("f");
            let record = Attrs::from([
                ("$owner".to_string(), Value::from("alice")),
                ("$policy".to_string(), Value::from(marked)),
                ("k".to_string(), Value::from("v")),
            ]);
            off.st.store.put_attrs(&folder, &record).expect("plant");
            let child = off.p("f/c");
            off.must_put(&off.alice, &child, r#"{"k":"v"}"#).await;

            // Control: where folder rules are on, this record keeps others from creating below it.
            let r = on.put(&on.bob, &off.p("f/on"), r#"{"k":"v"}"#).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "{at} control: {}", r.text());

            let r = off.put(&off.bob, &off.p("f/off"), r#"{"k":"v"}"#).await;
            if r.status != StatusCode::CREATED {
                failed.push(format!("{at} bob creating below: {} {}", r.status, r.text()));
            }
            let r = off.get(&off.alice, &format!("/act/{child}?meta=policy")).await;
            if r.status != StatusCode::OK || body_of(&r)["source"] == json!(folder) {
                failed.push(format!("{at} the child's policy: {} {}", r.status, r.text()));
            }
            let raw_uri = format!("/act/{folder}?meta=policy&raw=1");
            let raw = off.get(&off.alice, &raw_uri).await;
            if raw.status != StatusCode::OK || body_of(&raw)["inherit"] != json!(true) {
                failed.push(format!("{at} raw view: {} {}", raw.status, raw.text()));
            }

            // A write that carries no `$policy` is not about the marker.
            let r = off.put(&off.alice, &folder, r#"{"k":"v2"}"#).await;
            if r.status != StatusCode::NO_CONTENT || off.stored(&folder).get("$policy") != record.get("$policy") {
                failed.push(format!("{at} a data write: {} {}", r.status, r.text()));
            }

            let before = off.stored(&folder);
            let same: Value = serde_json::from_str(marked).expect("json");
            let r = off.put(&off.alice, &folder, &json!({ "$policy": same }).to_string()).await;
            let detail = body_of(&r)["detail"].as_str().unwrap_or_default().to_string();
            if r.status != StatusCode::BAD_REQUEST || !TRUE_OFF_NAMES.iter().all(|n| detail.contains(n)) {
                failed.push(format!("{at} rewriting with the marker: {} {}", r.status, r.text()));
            }
            if off.stored(&folder) != before {
                failed.push(format!("{at} rewriting with the marker changed the record"));
            }

            let without = json!({ "read": ["public"], "write": ["owner"], "delete": ["owner"] });
            let r = off.put(&off.alice, &folder, &json!({ "$policy": without }).to_string()).await;
            if r.status != StatusCode::NO_CONTENT || policy_of(&off, &folder) != without {
                failed.push(format!("{at} rewriting without it: {} {}", r.status, r.text()));
            }
        }
    }
    none_failed(failed);
}
