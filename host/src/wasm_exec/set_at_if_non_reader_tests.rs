//! `set-at-if` for a principal who may write a property and may not read it (a drop box, or a
//! declared member whose `acl` admits a write and no read): the call fails with
//! `precondition-failed` and writes nothing, whatever `expected` is (none included), without ever
//! comparing `expected` with a stored value. Spec: the objects draft, "Object Data Access".
//!
//! The decision lives in `ExecCtx::object_set_at_if`, which every verb tier (Wasm, JavaScript,
//! Python) reaches through the same import; `scripts/cas-test.sh` and
//! `scripts/py-parity-test.sh` drive the three tiers end to end on both executor backends.
//! Each negative case has a positive control: a principal who may read keeps the old behaviour.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::policy::{Policy, PropAcl, PropScope, PropertyDef, Subject};
use crate::store::MemStore;
use serde_json::json;

fn who(s: &str) -> Principal {
    Principal { subject: Some(s.into()), ..Default::default() }
}

fn exec() -> WasmtimeExecutor {
    let store: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
    WasmtimeExecutor::new(store).expect("executor")
}

/// alice's object under `policy`, holding the given members.
fn seed(exec: &WasmtimeExecutor, path: &str, policy: &str, members: &[(&str, &str)]) {
    let mut attrs = crate::store::Attrs::new();
    attrs.insert("$owner".into(), json!("alice"));
    attrs.insert("$policy".into(), json!(policy));
    for (k, v) in members {
        attrs.insert((*k).into(), json!(v));
    }
    exec.ctx.store.put_attrs(path, &attrs).expect("seed");
}

fn declare(exec: &WasmtimeExecutor, route: &str, name: &str, final_: bool, read: Subject, write: Subject) {
    declare_with(exec, route, name, final_, false, read, write)
}

fn declare_with(
    exec: &WasmtimeExecutor,
    route: &str,
    name: &str,
    final_: bool,
    inherit: bool,
    read: Subject,
    write: Subject,
) {
    let dv = DeployedVerb {
        call_owners: Default::default(),
        declared: Default::default(),
        owner_authored: false,
        code_writer: crate::registry::CodeWriter::NotOwner,
        anonymous_code: false,
        sha256: "deadbeef".into(),
        kind: VerbKind::Function,
        limits: Limits::default(),
        imports: vec![],
        allowed_calls: Default::default(),
        action_calls: Default::default(),
        policy: Policy::default_for("alice"),
        granted_compose: false,
        granted_data: true,
        granted_event: false,
        granted_llm: false,
        source_media_type: "application/wasm".into(),
        source_sha256: None,
        produces: None,
        description: None,
        requires: Vec::new(),
        http: None,
        schemas: Default::default(),
        data_properties: vec![PropertyDef {
            name: name.to_string(),
            scope: PropScope::Instance,
            final_,
            ty: None,
            default: None,
            max_bytes: None,
            inherit,
            acl: PropAcl { read: vec![read], write: vec![write] },
        }
        .into()],
        runs_as_owner: false,
        invoker_grant: false,
        invoker_via: Vec::new(),
        elevated: None,
        paused: false,
        code_fault: None,
        native: None,
    };
    exec.ctx.registry.insert(route, "decl", dv);
}

fn stored(exec: &WasmtimeExecutor, path: &str, name: &str) -> Option<serde_json::Value> {
    exec.ctx.store.get_attrs(path).unwrap_or_default().get(name).cloned()
}

fn cas(
    exec: &WasmtimeExecutor,
    path: &str,
    name: &str,
    value: &str,
    expected: Option<&str>,
    by: &Principal,
) -> Result<(), InvokeError> {
    exec.object_set_at_if(path, name, json!(value), expected.map(|e| json!(e)), by)
}

fn is_precondition_failed(r: &Result<(), InvokeError>) -> bool {
    matches!(r, Err(InvokeError::PreconditionFailed(_)))
}

const DROP_BOX: &str = r#"{"read":["owner"],"write":["public"],"delete":["owner"]}"#;
const OPEN_WRITE: &str = r#"{"read":["public"],"write":["public"],"delete":["owner"]}"#;

/// Drop box, stored `x`: the right value, a wrong one and none are all `precondition-failed`, and
/// the stored value is untouched. Controls: alice reads it, so the right value swaps and a wrong one fails.
#[test]
fn nr_drop_box_never_compares_expected() {
    let e = exec();
    seed(&e, "box/1", DROP_BOX, &[("k", "x")]);
    let bob = who("bob");
    for (label, expected) in [("the stored value", Some("x")), ("a wrong value", Some("zzz")), ("none", None)] {
        let r = cas(&e, "box/1", "k", "bob-was-here", expected, &bob);
        assert!(is_precondition_failed(&r), "expected = {label}: {r:?}");
        assert_eq!(stored(&e, "box/1", "k"), Some(json!("x")), "expected = {label}: nothing was written");
    }
    let r = cas(&e, "box/1", "k", "nope", Some("wrong"), &who("alice"));
    assert!(is_precondition_failed(&r), "control: a reader's wrong expected fails: {r:?}");
    cas(&e, "box/1", "k", "y", Some("x"), &who("alice")).expect("control: the owner's matching swap lands");
    assert_eq!(stored(&e, "box/1", "k"), Some(json!("y")));
}

/// A drop box that holds no value for the member answers the same: none does not create it.
#[test]
fn nr_drop_box_with_nothing_stored_still_fails_for_expected_none() {
    let e = exec();
    seed(&e, "box/2", DROP_BOX, &[("other", "v")]);
    let r = cas(&e, "box/2", "k", "bob-was-here", None, &who("bob"));
    assert!(is_precondition_failed(&r), "{r:?}");
    assert_eq!(stored(&e, "box/2", "k"), None, "nothing was written");
    cas(&e, "box/2", "k", "alice-was-here", None, &who("alice")).expect("control: the owner's create-if-absent lands");
}

/// On a set `final` property the same three cases are `precondition-failed`, never
/// `property-final` (which would say the property is already set). Control: the owner, who may
/// read, still gets `property-final` for a matching expected.
#[test]
fn nr_final_property_is_precondition_failed_not_property_final() {
    let e = exec();
    declare(&e, "fin/1", "f", true, Subject::Public, Subject::Public);
    seed(&e, "fin/1", DROP_BOX, &[("f", "x")]);
    let bob = who("bob");
    for (label, expected) in [("the stored value", Some("x")), ("a wrong value", Some("zzz")), ("none", None)] {
        let r = cas(&e, "fin/1", "f", "v2", expected, &bob);
        assert!(is_precondition_failed(&r), "expected = {label}: {r:?}");
    }
    assert_eq!(stored(&e, "fin/1", "f"), Some(json!("x")));
    let r = cas(&e, "fin/1", "f", "v2", Some("x"), &who("alice"));
    assert!(matches!(r, Err(InvokeError::PropertyFinal(_))), "control: a reader still gets property-final: {r:?}");
}

/// A declared member whose `acl` admits a write and no read, on an object bob may read: the same
/// three cases. Control: a member bob may read on the same object compares as ever.
#[test]
fn nr_member_acl_write_without_read_never_compares_expected() {
    let e = exec();
    declare(&e, "acl/1", "m", false, Subject::Owner, Subject::Public);
    seed(&e, "acl/1", OPEN_WRITE, &[("m", "x"), ("open", "o")]);
    let bob = who("bob");
    assert_eq!(e.ctx.object_get_at("acl/1", "m", &bob), None, "vacuity: get-at withholds m from bob");
    assert!(e.ctx.object_get_at("acl/1", "open", &bob).is_some(), "vacuity: the object itself is readable");
    for (label, expected) in [("the stored value", Some("x")), ("a wrong value", Some("zzz")), ("none", None)] {
        let r = cas(&e, "acl/1", "m", "bob-was-here", expected, &bob);
        assert!(is_precondition_failed(&r), "expected = {label}: {r:?}");
        assert_eq!(stored(&e, "acl/1", "m"), Some(json!("x")), "expected = {label}: nothing was written");
    }
    cas(&e, "acl/1", "open", "o2", Some("o"), &bob).expect("control: a member bob may read swaps on a match");
    let r = cas(&e, "acl/1", "open", "o3", Some("wrong"), &bob);
    assert!(is_precondition_failed(&r), "control: and fails on a mismatch: {r:?}");
    cas(&e, "acl/1", "m", "alice-was-here", Some("x"), &who("alice"))
        .expect("control: the owner reads m, so a match swaps");
}

/// A principal who lacks write authority is refused for that, not told `precondition-failed`: the
/// write decision comes first. A reader without write gets `forbidden` whatever `expected` is
/// (control); a non-reader without write gets the answer for a free path, which for none (a write
/// that would create) is `not-found`, and never a write.
#[test]
fn nr_write_authority_is_decided_before_the_precondition() {
    let e = exec();
    seed(&e, "ro/1", r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#, &[("k", "x")]);
    for expected in [Some("x"), Some("zzz"), None] {
        let r = cas(&e, "ro/1", "k", "v", expected, &who("bob"));
        assert!(matches!(r, Err(InvokeError::Forbidden(_))), "reader, expected {expected:?}: {r:?}");
    }
    seed(&e, "ro/2", r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#, &[("k", "x")]);
    let r = cas(&e, "ro/2", "k", "v", None, &who("bob"));
    assert!(matches!(r, Err(InvokeError::Forbidden(_)) | Err(InvokeError::NotFound)), "non-reader, none: {r:?}");
    assert_eq!(stored(&e, "ro/1", "k"), Some(json!("x")));
    assert_eq!(stored(&e, "ro/2", "k"), Some(json!("x")));
}

/// At a path that holds no object, `expected` is evaluated as for any caller: none creates the
/// object, a second create-if-absent fails.
#[test]
fn nr_no_object_at_the_path_evaluates_expected_as_usual() {
    let e = exec();
    cas(&e, "free/1", "k", "first", None, &who("bob")).expect("none creates the object");
    assert_eq!(stored(&e, "free/1", "k"), Some(json!("first")));
    let r = cas(&e, "free/1", "k", "second", None, &who("bob"));
    assert!(is_precondition_failed(&r), "a second create-if-absent: {r:?}");
    assert_eq!(stored(&e, "free/1", "k"), Some(json!("first")));
}

/// A declared `inherit` member that is not stored on the object and that the caller may not read
/// (no holder gives a readable value, and its acl withholds the default) is withheld by get-at, so
/// `expected` is never compared: none does not create it. Control: its owner creates it.
#[test]
fn nr_unstored_inherit_member_the_caller_cannot_read_never_compares_expected() {
    let e = exec();
    declare_with(&e, "inh/1", "m", false, true, Subject::Owner, Subject::Public);
    seed(&e, "inh/1", OPEN_WRITE, &[("other", "o")]);
    let bob = who("bob");
    assert_eq!(e.ctx.object_get_at("inh/1", "m", &bob), None, "vacuity: get-at withholds m from bob");
    let r = cas(&e, "inh/1", "m", "bob-was-here", None, &bob);
    assert!(is_precondition_failed(&r), "{r:?}");
    assert_eq!(stored(&e, "inh/1", "m"), None, "nothing was written");
    cas(&e, "inh/1", "m", "alice-was-here", None, &who("alice")).expect("control: the owner's create-if-absent lands");
}

/// The admitting half: an unstored `inherit` member the caller reads through its holder is readable,
/// so the compare runs. bob owns the holder `hold` and stores `m`; alice's child `hold/1` declares `m`
/// as `inherit` with `read: [owner]`. get-at gives bob his value, a matching `expected` swaps and a
/// wrong one is `precondition-failed`.
#[test]
fn nr_unstored_inherit_member_read_through_its_holder_compares_as_usual() {
    let e = exec();
    declare_with(&e, "hold/1", "m", false, true, Subject::Owner, Subject::Public);
    let mut holder = crate::store::Attrs::new();
    holder.insert("$owner".into(), json!("bob"));
    holder.insert("$policy".into(), json!(OPEN_WRITE));
    holder.insert("m".into(), json!("held"));
    e.ctx.store.put_attrs("hold", &holder).expect("seed the holder");
    seed(&e, "hold/1", OPEN_WRITE, &[("other", "o")]);
    let bob = who("bob");
    assert_eq!(
        e.ctx.object_get_at("hold/1", "m", &bob),
        Some(json!("held")),
        "vacuity: bob reads it through the holder"
    );
    let r = cas(&e, "hold/1", "m", "x", Some("wrong"), &bob);
    assert!(is_precondition_failed(&r), "a wrong expected fails: {r:?}");
    assert_eq!(stored(&e, "hold/1", "m"), None);
    cas(&e, "hold/1", "m", "mine", Some("held"), &bob).expect("the matching value swaps");
    assert_eq!(stored(&e, "hold/1", "m"), Some(json!("mine")));
}
