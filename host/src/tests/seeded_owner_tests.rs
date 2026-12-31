//! `owner` on an object that startup seeding marked does not name a caller without a subject where a change is decided;
//! everything else `anonymous` owns stays open to one (ADR-0193).
//!
//! Every store: cargo test -p restactd --lib seeded_owner
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::{json, Value};

use crate::ancestry_guard::CreateOrigin;
use crate::auth::Principal;
use crate::policy::SEEDED_ATTR;
use crate::store::Attrs;
use crate::tests::anchored_definitions_tests::raw;
use crate::tests::grants_tests::backends;
use crate::tests::path_depth_tests::{have_probe, name, report, rig_on, scratch, spec, Rig, Verb};

fn attrs(v: Value) -> Attrs {
    let stored = |v: &Value| if v.is_object() { json!(v.to_string()) } else { v.clone() }; // a policy is stored as text
    v.as_object().unwrap().iter().map(|(k, v)| (k.clone(), stored(v))).collect()
}

/// What seeding does with `members` at `path`.
fn seed(r: &Rig, path: &str, members: Value, mark: bool) -> Result<(), String> {
    r.st.exec
        .object_put_origin(
            path,
            &Principal::seeder(),
            attrs(members),
            Default::default(),
            None,
            CreateOrigin::Seed { mark },
        )
        .map(|_| ())
        .map_err(|e| format!("{e:?}"))
}

/// Each changing operation, `{p}` the other object's path, with whether it is a guest's alone and whether it reaches
/// the object that the verb is bound to.
const OPS: [(&str, bool, bool); 9] = [
    ("setat {p} k new", false, false),
    ("removeat {p} k", false, false),
    ("deleteat {p}", false, false),
    ("set k new", false, true),
    ("remove k", false, true),
    ("delete", false, true),
    ("cas {p} k \"new\" t:v", true, false),
    ("setbytesat {p} text/plain x", true, false),
    ("rmbytesat {p}", true, false),
];

#[tokio::test(flavor = "multi_thread")]
async fn owner_on_a_marked_object_is_not_a_caller_without_a_subject() {
    let probe = have_probe();
    let owner_only = json!({"read": ["public"], "write": ["owner"], "delete": ["owner"]});
    let mut failures = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let r = rig_on(b.store.clone(), atomic, None);
            let root = name("so");
            let _scratch = scratch(&b, &root);
            Verb::Native.deploy_as(&r, &format!("{root}/{{id}}"), "run", spec(&r.owner)).await;
            if let Some(w) = &probe {
                Verb::Guest(w).deploy_as(&r, &format!("{root}/{{id}}"), "guest", spec(&r.owner)).await;
            }
            for (n, (op, guest, bound)) in OPS.into_iter().enumerate() {
                // A compare-and-swap is not admitted under atomic invocation.
                if (guest && probe.is_none()) || (atomic && op.starts_with("cas")) {
                    continue;
                }
                for policy in [None, Some(&owner_only)] {
                    for mark in [true, false] {
                        let cell = format!("[{} atomic={atomic} policy={} mark={mark}] {op}", b.name, policy.is_some());
                        let path = format!("{root}/o{n}{}{}", u8::from(policy.is_some()), u8::from(mark));
                        let mut members = json!({"k": "v"});
                        if let Some(p) = policy {
                            members["$policy"] = p.clone();
                        }
                        seed(&r, &path, members, mark).expect("seeded");
                        let before = r.stored(&path);
                        assert_eq!(before.contains_key(SEEDED_ATTR), mark, "{cell}: the mark");
                        let at = if bound { path.clone() } else { format!("{root}/elsewhere") };
                        let verb = if guest { "guest" } else { "run" };
                        let body = format!("multi\n{}", op.replace("{p}", &path));
                        let uri = format!("/act/{at}:{verb}");
                        let got = raw(&r.st, "POST", &uri, None, Some("text/plain"), &body).await;
                        let after = r.stored(&path);
                        if mark {
                            if after != before || !got.text.contains("forbidden") {
                                failures.push(format!("{cell}: not refused: {} {}", got.status, got.text));
                            }
                        } else if !got.status.is_success() || got.text != "ok" {
                            failures.push(format!("{cell}: refused: {} {}", got.status, got.text));
                        } else if after == before && !op.starts_with("rmbytesat") {
                            failures.push(format!("{cell}: answered ok and changed nothing"));
                        }
                    }
                }
            }
        }
    }
    report(failures);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caller_without_a_subject_keeps_what_it_made_itself() {
    let mut failures = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let r = rig_on(b.store.clone(), atomic, None);
            let root = name("so");
            let _scratch = scratch(&b, &root);
            Verb::Native.deploy_as(&r, &format!("{root}/{{id}}"), "run", spec(&r.owner)).await;
            for op in ["setat {p} k one", "setat {p} k two", "removeat {p} k", "deleteat {p}"] {
                let body = op.replace("{p}", &format!("{root}/own"));
                let uri = format!("/act/{root}/elsewhere:run");
                let got = raw(&r.st, "POST", &uri, None, Some("text/plain"), &body).await;
                if got.text != "ok" || r.stored(&format!("{root}/own")).contains_key(SEEDED_ATTR) {
                    failures.push(format!("[{} atomic={atomic}] {op}: {} {}", b.name, got.status, got.text));
                }
            }
        }
    }
    report(failures);
}

#[test]
fn seeding_rewrites_what_it_marked_and_the_mark_follows_the_server() {
    for b in backends() {
        let r = rig_on(b.store.clone(), false, None);
        let root = name("so");
        let _scratch = scratch(&b, &root);
        let folder = json!({"k": "v", "$policy": {"inherit": true, "read": ["public"], "write": ["owner"], "delete": ["owner"]}});
        let item = format!("{root}/item");
        for (value, mark) in [("1", true), ("2", true), ("3", false), ("4", true)] {
            seed(&r, &root, folder.clone(), mark).expect("the folder");
            seed(&r, &item, json!({"k": value}), mark).expect("the item below it");
            for path in [&root, &item] {
                assert_eq!(r.stored(path).contains_key(SEEDED_ATTR), mark, "[{}] {path} {value}", b.name);
            }
            assert_eq!(r.stored(&item)["k"], json!(value), "[{}]", b.name);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_marked_folder_closes_what_it_governs() {
    let mut failures = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            for mark in [true, false] {
                let r = rig_on(b.store.clone(), atomic, None);
                let root = name("so");
                let _scratch = scratch(&b, &root);
                Verb::Native.deploy_as(&r, &format!("{root}-tools/{{id}}"), "run", spec(&r.owner)).await;
                // The delete list admits everyone, so only the ownership a governing folder's delete asks for is left.
                let folder =
                    json!({"$policy": {"inherit": true, "read": ["public"], "write": ["owner"], "delete": ["public"]}});
                seed(&r, &root, folder, mark).expect("the folder");
                let new = format!("{root}/new");
                for op in [format!("setat {new} k v"), format!("deleteat {new}"), format!("deleteat {root}")] {
                    let cell = format!("[{} atomic={atomic} mark={mark}] {op}", b.name);
                    if mark && op == format!("deleteat {new}") {
                        continue; // nothing was made
                    }
                    let before = (r.stored(&root), r.stored(&new));
                    let uri = format!("/act/{root}-tools/x:run");
                    let got = raw(&r.st, "POST", &uri, None, Some("text/plain"), &op).await;
                    let same = (r.stored(&root), r.stored(&new)) == before;
                    if mark && (!same || !got.text.starts_with("ERR:forbidden:")) || !mark && (same || got.text != "ok")
                    {
                        failures.push(format!("{cell}: {} {}", got.status, got.text));
                    }
                }
            }
        }
    }
    report(failures);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_marked_object_without_an_owner_is_closed_too() {
    let mut failures = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            for mark in [true, false] {
                let r = rig_on(b.store.clone(), atomic, None);
                let root = name("so");
                let _scratch = scratch(&b, &root);
                Verb::Native.deploy_as(&r, &format!("{root}-tools/{{id}}"), "run", spec(&r.owner)).await;
                let path = format!("{root}/item");
                b.store.put_attrs(&path, &attrs(json!({"k": "v"}))).unwrap();
                seed(&r, &path, json!({"k": "v"}), mark).expect("seeding writes it");
                assert!(!r.stored(&path).contains_key("$owner"), "[{}] control: it has no owner", b.name);
                let uri = format!("/act/{root}-tools/x:run");
                let got = raw(&r.st, "POST", &uri, None, Some("text/plain"), &format!("setat {path} k new")).await;
                let right = if mark { got.text.starts_with("ERR:forbidden:") } else { got.text == "ok" };
                if !right || (r.stored(&path)["k"] == "v") != mark {
                    failures.push(format!("[{} atomic={atomic} mark={mark}] {} {}", b.name, got.status, got.text));
                }
                seed(&r, &path, json!({"k": "again"}), mark).expect("a later boot writes it");
            }
        }
    }
    report(failures);
}

#[test]
fn a_backing_objects_mark_follows_the_server_in_both_binding_modes() {
    use crate::policy::ObjectBinding::{Implicit, Strict};
    for b in backends() {
        let mut r = rig_on(b.store.clone(), false, None);
        let root = name("so");
        let _scratch = scratch(&b, &root);
        let (made, route) = (format!("{root}/room"), format!("{root}/room:hi"));
        let secret = r.st.jwt_secret.clone();
        let boots = [
            (Strict, true, true),
            (Implicit, false, false),
            (Implicit, true, false),
            (Strict, true, true),
            (Strict, false, false),
        ];
        for (n, (binding, auth, marked)) in boots.into_iter().enumerate() {
            let st = std::sync::Arc::get_mut(&mut r.st).expect("one state");
            st.object_binding = binding;
            st.jwt_secret = secret.clone().filter(|_| auth);
            crate::bootstrap::ensure_backing_object(&r.st, &route);
            let stored = r.stored(&made);
            assert!(!stored.is_empty(), "[{}] boot {n}", b.name);
            assert_eq!(stored.contains_key(SEEDED_ATTR), marked, "[{}] boot {n}", b.name);
        }
        let st = std::sync::Arc::get_mut(&mut r.st).expect("one state");
        st.object_binding = Implicit;
        crate::bootstrap::ensure_backing_object(&r.st, &format!("{root}/other:hi"));
        assert!(r.stored(&format!("{root}/other")).is_empty(), "[{}] implicit mode creates none", b.name);
    }
}

#[test]
fn the_mark_takes_nothing_from_an_objects_size() {
    let full = |extra: usize| -> Attrs {
        let mut a: Attrs =
            (0..crate::wasm_exec::MAX_OBJECT_KEYS - 1 + extra).map(|i| (format!("k{i}"), json!(1))).collect();
        a.insert("$owner".into(), json!("anonymous"));
        a.insert(SEEDED_ATTR.into(), json!("1"));
        a
    };
    assert!(
        crate::wasm_exec::check_object_size_stamped(&full(0), None, None).is_ok(),
        "as many members as without the mark"
    );
    assert!(crate::wasm_exec::check_object_size_stamped(&full(1), None, None).is_err(), "control: one more is refused");
}
