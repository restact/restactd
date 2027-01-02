//! A verb at the service root has no object (ADR-0160 D1): every call that would write one is refused `forbidden`,
//! by either name, and nothing is held or stored under the empty path. Its `shared` names are written as any verb's.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::store_read_fault_tests::{frame, principal};
use super::write_scope_site_tests::bound;
use super::*;
use crate::policy::{Policy, PropAcl, Subject};
use crate::store::MemStore;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, uniq};
use rest_act::plugin::object::Host as _;
use serde_json::json;

type Outcome = std::result::Result<(), InvocationError>;
type Call = fn(&mut HostState) -> Outcome;

/// Every call that writes the bound object, and every call that names it by the empty path.
const CALLS: [(&str, Call); 15] = [
    ("set", |st| st.set_value("k".into(), json!("w"), false)),
    ("remove", |st| st.remove("k".into())),
    ("set-subject", |st| st.set_subject("k".into()).unwrap()),
    ("set-bytes", |st| st.set_bytes("image/png".into(), vec![1, 2, 3]).unwrap()),
    ("remove-bytes", |st| st.remove_bytes()),
    ("set-at", |st| st.set_at_value(String::new(), "k".into(), json!("w"), false)),
    ("update-at", |st| st.write_at(String::new(), "k".into(), json!("w"), PropWrite::Update)),
    ("remove-at", |st| st.remove_at("/".into(), "k".into()).unwrap()),
    ("set-subject-at", |st| st.set_subject_at("/".into(), "k".into()).unwrap()),
    ("set-bytes-at", |st| st.set_bytes_at(String::new(), "image/png".into(), vec![1, 2, 3]).unwrap()),
    ("remove-bytes-at", |st| st.remove_bytes_at(String::new()).unwrap()),
    ("delete-at", |st| st.delete_at(String::new()).unwrap()),
    ("set-at-if", |st| st.set_at_if_value(String::new(), "k".into(), json!("w"), None)),
    ("update-at-if", |st| {
        let swap = Swap::Update { value: json!("w"), compare: None };
        st.swap_at(String::new(), "k".into(), Some(json!("v0")), swap)
    }),
    ("remove-at-if", |st| st.swap_at(String::new(), "k".into(), Some(json!("v0")), Swap::Remove { compare: None })),
];

#[test]
fn every_write_of_an_unbound_frame_is_forbidden_before_any_read() {
    let mut bad = Vec::new();
    for atomic in [false, true] {
        // The atomic level refuses a compare-and-swap for every target (ADR-0046).
        for (name, call) in CALLS.into_iter().filter(|(n, _)| !(atomic && n.ends_with("-if"))) {
            for row in [&[][..], &[("k", "v0")][..]] {
                let store = FaultStore::new(Arc::new(MemStore::new()));
                let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
                exec.set_atomic_invocation(atomic);
                let exec = Arc::new(exec);
                let stored: crate::store::Attrs = row.iter().map(|(k, v)| (k.to_string(), json!(v))).collect();
                if !stored.is_empty() {
                    store.put_attrs("", &stored).expect("seed");
                }
                let mut st = frame(&exec, "alice");
                st.data = Some(bound("", "", row, row.is_empty()));
                let reads = store.get_attrs_log().len();
                let what = format!("{name} atomic={atomic} stored={}", !row.is_empty());
                match call(&mut st) {
                    Err(e) if e.code == "forbidden" => {}
                    other => bad.push(format!("{what}: {other:?}")),
                }
                if store.get_attrs_log().len() != reads {
                    bad.push(format!("{what}: the store was read"));
                }
                let d = st.data.as_mut().unwrap();
                if !d.wrote_instance.is_empty() || !d.foreign.is_empty() || d.deleted {
                    bad.push(format!("{what}: something is held"));
                }
                if let Err(e) = persist_object_data_checked(&exec.ctx, d, &principal("alice"), atomic, None) {
                    bad.push(format!("{what}: the commit failed: {e:?}"));
                }
                let now = store.get_attrs("").unwrap();
                if now != stored {
                    bad.push(format!("{what}: the store holds {now:?}"));
                }
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// A native root verb on every backend. One that catches the refusals stores nothing but its `shared` name.
#[test]
fn a_native_root_verb_stores_its_shared_name_and_no_object() {
    let mut bad = Vec::new();
    for atomic in [false, true] {
        for b in backends() {
            let what = format!("{} atomic={atomic}", b.name);
            let mut exec = WasmtimeExecutor::new(b.store.clone()).expect("executor");
            exec.set_atomic_invocation(atomic);
            let tag: String = uniq("uw").chars().filter(|c| c.is_ascii_alphanumeric()).collect();
            let (name, cnt, verb) = (format!("k{tag}"), format!("cnt{tag}"), format!(":{tag}"));
            let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
            spec.granted_data = true;
            spec.data_properties = vec![PropertyDef {
                name: cnt.clone(),
                scope: PropScope::Shared,
                final_: false,
                ty: None,
                default: None,
                max_bytes: None,
                inherit: false,
                acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Public] },
            }];
            let (n, c) = (name.clone(), cnt.clone());
            exec.register_native_verb(
                &verb,
                spec,
                Arc::new(move |ctx: &mut NativeCtx| {
                    if ctx.input() == b"uncaught" {
                        ctx.set(&n, "w")?;
                        return Ok(Vec::new());
                    }
                    let mut heard = Vec::new();
                    for (call, r) in [
                        ("set", ctx.set(&n, "w")),
                        ("set_value", ctx.set_value(&n, &json!(1))),
                        ("set_subject", ctx.set_subject(&n)),
                        ("remove", ctx.remove(&n)),
                        ("set_at", ctx.set_at("", &n, "w")),
                        ("update_at", ctx.update_at("/", &n, "w")),
                        ("remove_at", ctx.remove_at("", &n)),
                        ("shared", ctx.set(&c, "1")),
                    ] {
                        heard.push(format!("{call}={}", r.map_or_else(|e| e.code, |()| "ok".into())));
                    }
                    heard.push(format!("get={:?}", ctx.get(&n)?));
                    Ok(heard.join(" ").into_bytes())
                }),
            );
            let exec = Arc::new(exec);
            let run = |input: &[u8]| exec.invoke(&verb, Some(VerbKind::Action), &principal("alice"), input.to_vec());
            let want = "set=forbidden set_value=forbidden set_subject=forbidden remove=forbidden set_at=forbidden \
                        update_at=forbidden remove_at=forbidden shared=ok get=None";
            match run(b"") {
                Ok(out) if out == want.as_bytes() => {}
                Ok(out) => bad.push(format!("{what}: {}", String::from_utf8_lossy(&out))),
                Err(e) => bad.push(format!("{what}: {e:?}")),
            }
            match run(b"uncaught") {
                Err(e) if e.to_string().starts_with("forbidden: ") => {}
                other => bad.push(format!("{what}: an uncaught refusal gave {other:?}")),
            }
            // The same definition called on an object has that object.
            let object = format!("o{tag}");
            let on = exec.invoke(
                &format!("{object}{verb}"),
                Some(VerbKind::Action),
                &principal("alice"),
                b"uncaught".to_vec(),
            );
            if on.is_err() || b.store.get_attrs(&object).unwrap().get(&name) != Some(&json!("w")) {
                bad.push(format!("{what}: called on an object it did not write: {on:?}"));
            }
            if let Some(v) = b.store.get_attrs("").unwrap().get(&name) {
                bad.push(format!("{what}: the store holds {v} under the empty path"));
            }
            let home = crate::registry::canonical_route(&verb);
            let shared = b.store.get_attrs(&format!("@shared/{}", home.split(':').next().unwrap())).unwrap();
            if shared.get(&cnt) != Some(&json!("1")) {
                bad.push(format!("{what}: the shared name was not stored: {shared:?}"));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}
