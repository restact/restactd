//! A verb reads back what it is creating. The commit stamps `$owner`, so until then the read gate judges a
//! pending creation as its creator's (ADR-0112 D5), and a marked anchor still decides alone (ADR-0062).

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::policy::{Policy, PropAcl, PropScope, PropertyDef, Subject};
use crate::store::Attrs;
use crate::tests::grants_tests::{backends, call, token, uniq, SECRET};
use crate::wasm_exec::{NativeCtx, NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};
use crate::InvocationError;

/// Reading is handed down from a folder that only its owner reads.
const HANDING: &str = r#"{"read":["owner"],"inherit":["read"]}"#;
/// A marked anchor below which bob writes and does not read.
const MARKED: &str = r#"{"inherit":true,"read":["owner"],"write":["owner","sub:bob"],"delete":["owner"]}"#;

/// A declared, an undeclared, an inherited and a shared member.
const NAMES: [&str; 4] = ["k", "u", "inh", "sh"];

fn prop(name: &str, scope: PropScope, read: Subject, default: Option<&str>) -> PropertyDef {
    PropertyDef {
        name: name.to_string(),
        scope,
        final_: false,
        ty: None,
        default: default.map(Value::from),
        max_bytes: None,
        inherit: default.is_some(),
        acl: PropAcl { read: vec![read], write: vec![Subject::Owner] },
    }
}

/// Creates its own object and a second one, then reads every name through `get` and through `get-at` of each.
/// `before` is what the shared member reads as while nothing is written.
fn read_back() -> NativeHandler {
    Arc::new(|ctx: &mut NativeCtx| -> Result<Vec<u8>, InvocationError> {
        let own = ctx.object_path().to_string();
        let other = format!("{own}other");
        let before = [ctx.get("sh")?, ctx.get_at(&own, "sh")?];
        for name in ["k", "u"] {
            ctx.set(name, "kept")?;
            ctx.set_at(&other, name, "kept")?;
        }
        let (mut get, mut at_own, mut at_other) = (Vec::new(), Vec::new(), Vec::new());
        for name in NAMES {
            get.push(ctx.get(name)?);
            at_own.push(ctx.get_at(&own, name)?);
            at_other.push(ctx.get_at(&other, name)?);
        }
        Ok(json!({"before": before, "get": get, "own": at_own, "other": at_other}).to_string().into_bytes())
    })
}

/// Bob runs the verb below alice's folder; `want` is what every door answers, and `after` the status of his
/// `GET` of each object once the call has committed.
async fn check(folder: &str, rules: &[bool], want: Value, after: StatusCode) {
    for backend in backends() {
        for atomic in [false, true] {
            for &inherit in rules {
                let at = format!("[{}/atomic {atomic}/rules {inherit}]", backend.name);
                let root: String = uniq("pr").chars().filter(char::is_ascii_alphanumeric).collect();
                let shared = format!("@shared/{root}/f/{{id}}");
                let _scratch = backend.scratch_also(&root, &[&shared]);
                let store = backend.store.clone();

                let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
                exec.set_atomic_invocation(atomic);
                exec.set_policy_inheritance(inherit);
                let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
                spec.granted_data = true;
                spec.data_properties = vec![
                    prop("k", PropScope::Instance, Subject::Owner, None),
                    prop("inh", PropScope::Instance, Subject::Owner, Some("default")),
                    prop("sh", PropScope::Shared, Subject::Public, None),
                ];
                exec.register_native_verb(&format!("{root}/f/{{id}}:make"), spec, read_back());
                let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
                let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
                st.store = store.clone();
                st.policy_inheritance = inherit;
                let st = Arc::new(st);

                let mut record = Attrs::new();
                record.insert("$owner".into(), "alice".into());
                record.insert("$policy".into(), folder.into());
                store.put_attrs(&format!("{root}/f"), &record).expect("plant");
                let mut state = Attrs::new();
                state.insert("sh".into(), "stated".into());
                store.put_attrs(&shared, &state).expect("plant");

                let bob = token("bob");
                let r = call(&st, "POST", &format!("/act/{root}/f/n:make"), Some(&bob), None).await;
                assert_eq!(r.status, StatusCode::OK, "{at} {}", r.text);
                assert_eq!(r.json, want, "{at}");
                for path in [format!("{root}/f/n"), format!("{root}/f/nother")] {
                    let r = call(&st, "GET", &format!("/act/{path}"), Some(&bob), None).await;
                    assert_eq!(r.status, after, "{at} {path}: {}", r.text);
                }
            }
        }
    }
}

const PROBE: &str = "../examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm";

/// Bytes staged on an object being created read back in the same call, below a folder whose `$policy` cannot be
/// read: nothing above is read for the creator. The bound object, and a second one where writes commit together.
#[tokio::test(flavor = "multi_thread")]
async fn a_verb_reads_back_the_bytes_of_what_it_creates() {
    let Ok(probe) = std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(PROBE)) else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "obj_probe.wasm");
        return;
    };
    for backend in backends() {
        for atomic in [false, true] {
            let at = format!("[{}/atomic {atomic}]", backend.name);
            let root: String = uniq("pb").chars().filter(char::is_ascii_alphanumeric).collect();
            let _scratch = backend.scratch_also(&root, &[]);
            let store = backend.store.clone();
            let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
            exec.set_atomic_invocation(atomic);
            let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
            let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
            st.store = store.clone();
            let st = Arc::new(st);

            let send = |uri: String, who: &str, content_type: &str, body: Vec<u8>| {
                let request = axum::http::Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(axum::http::header::AUTHORIZATION, format!("Bearer {}", token(who)))
                    .header(axum::http::header::CONTENT_TYPE, content_type)
                    .body(axum::body::Body::from(body))
                    .expect("request");
                let router = crate::grants::test_router(&st);
                async move {
                    let response = tower::ServiceExt::oneshot(router, request).await.expect("response");
                    let status = response.status();
                    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("body");
                    (status, String::from_utf8_lossy(&body).into_owned())
                }
            };
            let deploy =
                format!("/act/modules?verb={root}/{{id}}:run&kind=action&exec=public&object=allow&wall_ms=30000");
            let (status, text) =
                send(deploy.replace('{', "%7B").replace('}', "%7D"), "alice", "application/wasm", probe.clone()).await;
            assert_eq!(status, StatusCode::CREATED, "{at} deploy obj-probe: {text}");
            let folder = Attrs::from([("$owner".into(), "alice".into()), ("$policy".into(), "not json".into())]);
            store.put_attrs(&root, &folder).expect("plant");

            let mut ops = vec!["setbytes text/plain own".to_string(), "bytestext".to_string()];
            let mut want = vec!["ok", "type=text/plain text=own"];
            if atomic {
                ops.push(format!("setbytesat {root}/m text/plain other"));
                ops.push(format!("bytesattext {root}/m"));
                want.extend(["ok", "type=text/plain text=other"]);
            }
            let ops = format!("multi\n{}", ops.join("\n"));
            let (status, text) = send(format!("/act/{root}/n:run"), "bob", "text/plain", ops.into_bytes()).await;
            assert_eq!((status, text), (StatusCode::OK, want.join("\n")), "{at}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_verb_reads_back_what_it_creates_below_a_handing_folder() {
    let all = json!(["kept", "kept", "default", "stated"]);
    let want = json!({"before": [null, null], "get": all, "own": all, "other": all});
    check(HANDING, &[false, true], want, StatusCode::OK).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_marked_anchor_alone_decides_the_read_back_of_a_creation() {
    let none = json!([null, null, null, null]);
    let want = json!({"before": [null, null], "get": none, "own": none, "other": none});
    check(MARKED, &[true], want, StatusCode::NOT_FOUND).await;
}
