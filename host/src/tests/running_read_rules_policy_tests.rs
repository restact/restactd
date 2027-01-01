//! A `get` answers from the copy of the object a call loaded only what the caller could have read (ADR-0080).
//!
//! Every case holds the call on a gate read, changes the store and lets the call go on, so no case depends on
//! timing. Each table runs on every store and reports all its wrong answers at once, without printing a value read.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::store::{Attrs, PropertyDefRecord, Store};
use crate::tests::grants_tests::backends;
use crate::tests::running_read_rules_case_tests::{declare, deploy_declarer, route, set_props, At, OTHER};
use crate::tests::running_read_rules_change_tests::{prop, window_log};
use crate::tests::running_read_rules_moment_tests::{at_gate, start};
use crate::tests::running_read_rules_tests::{assert_still_parked, script, Cfg, Fx, MEMBER, NONE, VALUE};
use crate::wasm_exec::inherit_test_hooks::{self as hooks, Point};
use crate::wasm_exec::{NativeVerbSpec, VerbKind};

const MINE: &str = "fixture-own-9";
pub(super) const STORED: &str = "fixture-value-8";
pub(super) const PUBLIC: &[&str] = &["public"];
pub(super) const OWNER: &[&str] = &["owner"];

/// How the folder's policy reaches the objects below it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Rule {
    /// `inherit: true`, which needs folder rules on.
    Anchor,
    /// `inherit: ["read"]`.
    HandDown,
}

/// Each way down, with folder rules on or off where it can be either.
pub(super) const WAYS: [(Rule, bool); 3] = [(Rule::Anchor, true), (Rule::HandDown, false), (Rule::HandDown, true)];
pub(super) const ANCHOR: [(Rule, bool); 1] = [(Rule::Anchor, true)];

/// A policy of a folder that `read` may read by, and alice and bob may write under.
pub(super) fn above(rule: Rule, read: &str) -> Value {
    let inherit = match rule {
        Rule::Anchor => json!(true),
        Rule::HandDown => json!(["read"]),
    };
    json!({"read":[read],"write":["owner","sub:bob"],"delete":["owner"],"inherit":inherit})
}

/// An object's own policy that takes its readers from above, and lets bob write it.
fn takes_in() -> Value {
    json!({"read":["inherited"],"write":["owner","sub:bob"],"delete":["owner"]})
}

/// Alice's `PUT` of exactly this body.
pub(super) async fn put(fx: &Fx, path: &str, body: Value) {
    let (status, text) = fx.send("PUT", path, "application/json", &body.to_string()).await;
    assert!(matches!(status, StatusCode::CREATED | StatusCode::NO_CONTENT), "PUT {path}: {status} {text}");
}

pub(super) async fn delete(fx: &Fx, path: &str) {
    let (status, text) = fx.send("DELETE", path, "application/json", "").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "DELETE {path}: {text}");
    assert!(stored(fx, path).is_empty(), "setup: {path} is gone");
}

pub(super) fn stored(fx: &Fx, path: &str) -> Attrs {
    fx.st.store.get_attrs(path).expect("read")
}

/// Changes a stored record directly, for what `PUT` does not change.
pub(super) fn rewrite(fx: &Fx, path: &str, change: impl FnOnce(&mut Attrs)) {
    let mut record = stored(fx, path);
    change(&mut record);
    fx.st.store.put_attrs(path, &record).expect("write");
}

/// A folder at the fixture's root, closed to bob, and an object below it.
pub(super) struct World {
    pub(super) fx: Fx,
    rule: Rule,
    pub(super) folder: String,
    /// The object, below the folder.
    pub(super) o: String,
    /// Where the changes are made, when not on the server the call runs on.
    pub(super) writer: Option<Fx>,
}

impl World {
    pub(super) async fn new(store: Arc<dyn Store>, way: (Rule, bool), atomic: bool) -> World {
        World::bound(store, way, atomic, false).await
    }

    /// [`World::new`] under strict or implicit object binding.
    async fn bound(store: Arc<dyn Store>, (rule, folder_rules): (Rule, bool), atomic: bool, strict: bool) -> World {
        let fx = Fx::new(store, Cfg { atomic, folder_rules, strict, ..Cfg::default() }).await;
        let o = fx.o();
        let folder = fx.root.clone();
        let w = World { fx, rule, folder, o, writer: None };
        put(&w.fx, &w.fx.root, json!({"x":"1","$policy":above(rule, "owner")})).await;
        put(&w.fx, &w.o, json!({"x":"1", MEMBER: VALUE})).await;
        w
    }

    pub(super) fn shared_key(&self) -> String {
        format!("@shared/{}/{{id}}", self.folder)
    }

    pub(super) async fn apply(&self, steps: &[Step]) {
        let fx = self.writer.as_ref().unwrap_or(&self.fx);
        let (o, folder) = (self.o.as_str(), self.folder.as_str());
        for step in steps {
            match *step {
                Step::Open => put(fx, folder, json!({"$policy":above(self.rule, "public")})).await,
                Step::Close => put(fx, folder, json!({"$policy":above(self.rule, "owner")})).await,
                Step::OpenList => {
                    let mut policy = above(self.rule, "owner");
                    policy["list"] = json!(["public"]);
                    put(fx, folder, json!({ "$policy": policy })).await;
                }
                Step::RemovePolicy => {
                    put(fx, folder, json!({"$policy":null})).await;
                    assert!(!stored(fx, folder).contains_key("$policy"), "setup: the folder has no policy");
                }
                Step::DeleteFolder => delete(fx, folder).await,
                Step::Nearer => {
                    let mid = format!("{folder}/d");
                    put(fx, &mid, json!({"x":"1","$policy":above(self.rule, "public")})).await;
                }
                Step::FolderOwner(who) => rewrite(fx, folder, |r| {
                    r.insert("$owner".to_string(), Value::from(who));
                }),
                Step::FolderReader(who) => put(fx, folder, json!({ "reader": who })).await,
                Step::Set(name, value) => put(fx, o, json!({ name: value })).await,
                Step::Erase(name) => {
                    put(fx, o, json!({ name: null })).await;
                    assert!(!stored(fx, o).contains_key(name), "setup: erased");
                }
                Step::Drop(name) => rewrite(fx, o, |r| {
                    r.remove(name);
                }),
                Step::EraseAbove => {
                    let ws = format!("{folder}/ws");
                    put(fx, &ws, json!({ MEMBER: null })).await;
                    assert!(!stored(fx, &ws).contains_key(MEMBER), "setup: erased above");
                }
                Step::SetAbove(name, value) => put(fx, &format!("{folder}/ws"), json!({ name: value })).await,
                Step::Delete => delete(fx, o).await,
                Step::Recreate(value) => {
                    let mut record = Attrs::new();
                    record.insert("$owner".to_string(), Value::from("carol"));
                    record.insert("x".to_string(), Value::from("2"));
                    if let Some(v) = value {
                        record.insert(MEMBER.to_string(), Value::from(v));
                    }
                    fx.st.store.put_attrs(o, &record).expect("write");
                }
                Step::Shared(value) => rewrite(fx, &self.shared_key(), |r| {
                    assert!(r.contains_key(MEMBER), "setup: the shared value is stored");
                    match value {
                        Some(v) => r.insert(MEMBER.to_string(), Value::from(v)),
                        None => r.remove(MEMBER),
                    };
                }),
                Step::OtherShared(value) => {
                    let key = format!("@shared/{o}");
                    rewrite(fx, &key, |r| {
                        match value {
                            Some(v) => r.insert(MEMBER.to_string(), Value::from(v)),
                            None => r.remove(MEMBER),
                        };
                    });
                }
                Step::FailReads => fx.fault.fail_get_attrs(o),
                Step::OpenToRead => {
                    let mut policy = above(self.rule, "public");
                    policy["write"] = json!(["owner"]);
                    put(fx, folder, json!({ "$policy": policy })).await;
                }
                Step::OwnPolicy { read, writers } => {
                    let policy = json!({"read":read,"write":writers,"delete":["owner"]});
                    put(fx, o, json!({ "$policy": policy })).await;
                }
                Step::LeadWriters(writers) => {
                    set_props(fx, &format!("{folder}/{{id}}:lead"), vec![prop("lead", "instance", PUBLIC, writers)]);
                }
                Step::Create { editor, member } => {
                    let mut body = json!({ "x": "1", "note": "m", "editor": editor });
                    if member {
                        body[MEMBER] = Value::from(VALUE);
                    }
                    put(fx, o, body).await;
                }
                Step::TagReader => {
                    set_props(fx, &format!("{folder}/{{id}}:keep"), with_default(true, &["owner", "sub:bob"]));
                }
                Step::CreateElsewhere => {
                    assert!(fx.run("bob", "run", "set x 1") == ["ok"], "setup: bob stores the object");
                    assert!(stored(fx, o).contains_key("x"), "setup: the object is stored");
                }
                Step::Deleters(deleters) => {
                    let policy = json!({"read":["owner"],"write":["owner","sub:bob"],"delete":deleters});
                    put(fx, o, json!({ "$policy": policy })).await;
                }
                Step::FailSharedReads => fx.fault.fail_get_attrs(&self.shared_key()),
                Step::Heal => fx.fault.heal(),
                Step::ObjectOwner(who) => rewrite(fx, o, |r| {
                    r.insert("$owner".to_string(), Value::from(who));
                }),
                Step::LeadList => put(fx, o, json!({ "lead": ["alice"] })).await,
                Step::CreateUnowned => rewrite(fx, o, |r| {
                    assert!(r.is_empty(), "setup: nothing stored");
                    r.insert("x".to_string(), Value::from("1"));
                }),
                Step::ObjectPolicy => {
                    let policy = json!({"read":["public"],"write":["owner"],"delete":["owner"]});
                    rewrite(fx, o, |r| {
                        r.insert("$policy".to_string(), Value::from(policy.to_string()));
                    });
                }
            }
        }
    }

    /// Runs `ops` on `bound`, a route part of `pattern`, making `changes[i]` while the call is held before
    /// `ops[i]`. The answers of `ops`.
    async fn play(
        &self,
        pattern: &str,
        bound: &str,
        who: &str,
        ops: &[String],
        changes: &[(usize, &[Step])],
    ) -> Vec<String> {
        let fx = &self.fx;
        let gates = [fx.gate(), fx.gate2()];
        assert!(changes.len() <= gates.len(), "setup: two holds at most");
        let mut input = ops.to_vec();
        let mut holds = Vec::new();
        for (n, (at, _)) in changes.iter().enumerate() {
            input.insert(at + n, format!("hold {}", gates[n]));
            holds.push(at + n);
        }
        let begin = || start(fx, pattern, bound, who, &input);
        let call = match changes {
            [] => begin(),
            [(_, first)] => at_gate(fx, &gates[0], begin, || self.apply(first)).await.0,
            [(_, first), (_, second), ..] => {
                let (call, park) = at_gate(fx, &gates[0], begin, || async {
                    let park = fx.fault.park_next_get_attrs(&gates[1]);
                    self.apply(first).await;
                    park
                })
                .await;
                assert!(park.wait_reached(Duration::from_secs(60)), "the second hold did not fire");
                let parked = Instant::now();
                self.apply(second).await;
                assert_still_parked(parked);
                park.release();
                call
            }
        };
        let (_ended, out) = call.end();
        assert!(out.len() == input.len(), "the call ran to its end: {} of {} answers", out.len(), input.len());
        out.into_iter().enumerate().filter(|(i, _)| !holds.contains(i)).map(|(_, l)| l).collect()
    }

    /// The call bound to the object itself.
    pub(super) async fn on_object(&self, who: &str, ops: &[String], changes: &[(usize, &[Step])]) -> Vec<String> {
        let (parent, _) = self.o.rsplit_once('/').expect("below the folder");
        self.play(&format!("{parent}/{{id}}"), &self.o, who, ops, changes).await
    }

    /// The call bound to another object, `home`.
    pub(super) async fn elsewhere(&self, ops: &[String], changes: &[(usize, &[Step])]) -> Vec<String> {
        let home = format!("{}/home", self.fx.root);
        put(&self.fx, &home, json!({"x":"1"})).await;
        self.play(&format!("{}/{{id}}", self.fx.root), &home, "bob", ops, changes).await
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Step {
    /// The folder's policy lets anyone read.
    Open,
    Close,
    /// The folder's policy lets anyone list and nobody new read.
    OpenList,
    RemovePolicy,
    DeleteFolder,
    /// A folder between the object and the first one, open to anyone.
    Nearer,
    FolderOwner(&'static str),
    FolderReader(&'static str),
    Set(&'static str, &'static str),
    Erase(&'static str),
    /// Removes the name from the stored record.
    Drop(&'static str),
    /// Removes the value from `ws`, the object's parent in the inherited cases.
    EraseAbove,
    /// Alice puts this on `ws`, which stores it if nothing was there.
    SetAbove(&'static str, &'static str),
    Delete,
    /// Another principal stores the object anew.
    Recreate(Option<&'static str>),
    /// The stored `shared` value becomes this one, or goes.
    Shared(Option<&'static str>),
    /// The stored value of the definition at the object's own path becomes this one, or goes.
    OtherShared(Option<&'static str>),
    /// Every later read of the object's row fails.
    FailReads,
    /// The folder's policy lets anyone read and nobody new write.
    OpenToRead,
    /// Alice gives the object this policy of its own.
    OwnPolicy {
        read: &'static [&'static str],
        writers: &'static [&'static str],
    },
    /// The declaration of `lead` lets these write it.
    LeadWriters(&'static [&'static str]),
    /// Alice stores the object, absent until now, with `editor`, and with the member where it is the object's own.
    Create {
        editor: &'static str,
        member: bool,
    },
    /// Bob stores the object, absent until now, in a call of its own.
    CreateElsewhere,
    /// The declaration of `tag`, with its default, lets bob read it by name.
    TagReader,
    /// The object's own policy lets bob write, only alice read, and these delete.
    Deleters(&'static [&'static str]),
    /// Every later read of the row of `shared` values fails.
    FailSharedReads,
    Heal,
    ObjectOwner(&'static str),
    /// Alice makes `lead` a list of names.
    LeadList,
    /// The object, absent until now, is stored with no owner.
    CreateUnowned,
    /// The object gets a policy of its own that anyone may read by.
    ObjectPolicy,
}

pub(super) fn get(name: &str) -> String {
    format!("get {name}")
}

/// Changes made while the call is held, and what `get` of the member and of `x` then answer.
struct Row {
    name: &'static str,
    during: &'static [Step],
    member: &'static str,
    x: &'static str,
}

const fn row(name: &'static str, during: &'static [Step], member: &'static str, x: &'static str) -> Row {
    Row { name, during, member, x }
}

/// Each row as bob, held before his first `get`, on each of `ways`. `shape` prepares the world.
async fn table<F, Fut>(ways: &[(Rule, bool)], shape: F, rows: &[Row])
where
    F: Fn(World) -> Fut,
    Fut: std::future::Future<Output = World>,
{
    let mut wrong = Vec::new();
    for b in backends() {
        for &way in ways {
            for r in rows {
                let w = shape(World::new(b.store.clone(), way, false).await).await;
                let out = w.on_object("bob", &[get(MEMBER), get("x")], &[(0, r.during)]).await;
                let case = format!("[{}] {way:?} {}", b.name, r.name);
                if out[0] != r.member {
                    wrong.push(format!("{case}: the member"));
                }
                if out[1] != r.x {
                    wrong.push(format!("{case}: x"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

async fn plain(w: World) -> World {
    w
}

/// The object takes the folder's readers in by its own policy.
pub(super) async fn taking_in(w: World) -> World {
    put(&w.fx, &w.o, json!({ "$policy": takes_in() })).await;
    w
}

/// The object sits one folder further down.
async fn deeper(mut w: World) -> World {
    w.o = format!("{}/d/o", w.fx.root);
    put(&w.fx, &w.o, json!({"x":"1", MEMBER: VALUE})).await;
    w
}

/// The closed folder sits in one that lets anyone read, which decides once the closed one has no policy.
async fn nested(mut w: World) -> World {
    w.folder = format!("{}/d", w.fx.root);
    w.o = format!("{}/o", w.folder);
    put(&w.fx, &w.folder, json!({"x":"1","$policy":above(w.rule, "owner")})).await;
    put(&w.fx, &w.fx.root, json!({"$policy":above(w.rule, "public")})).await;
    put(&w.fx, &w.o, json!({"x":"1", MEMBER: VALUE})).await;
    w
}

/// The folder names its reader in a property.
async fn named_reader(w: World) -> World {
    let mut policy = above(w.rule, "prop:reader");
    policy["write"] = json!(["owner"]);
    put(&w.fx, &w.fx.root, json!({"reader":"alice","$policy":policy})).await;
    w
}

#[tokio::test]
async fn a_get_under_a_folder_opened_during_the_call_answers_the_value_as_stored() {
    let rows = [
        row("value removed", &[Step::Erase(MEMBER), Step::Open], NONE, "1"),
        row("control: value stored", &[Step::Open], VALUE, "1"),
    ];
    table(&WAYS, plain, &rows).await;
}

#[tokio::test]
async fn a_get_after_the_folder_policy_goes_answers_the_value_as_stored() {
    let rows = [
        row("value removed, policy removed", &[Step::Erase(MEMBER), Step::RemovePolicy], NONE, "1"),
        row("control: policy removed", &[Step::RemovePolicy], VALUE, "1"),
        row("value removed, folder deleted", &[Step::Erase(MEMBER), Step::RemovePolicy, Step::DeleteFolder], NONE, "1"),
        row("control: folder deleted", &[Step::RemovePolicy, Step::DeleteFolder], VALUE, "1"),
    ];
    table(&WAYS, nested, &rows).await;
}

#[tokio::test]
async fn a_get_under_a_new_nearer_folder_answers_the_value_as_stored() {
    let rows = [
        row("value removed", &[Step::Erase(MEMBER), Step::Nearer], NONE, "1"),
        row("control: value stored", &[Step::Nearer], VALUE, "1"),
    ];
    table(&WAYS, deeper, &rows).await;
}

#[tokio::test]
async fn an_object_that_takes_readers_in_is_read_as_stored_when_the_folder_opens() {
    let rows = [
        row("value removed", &[Step::Erase(MEMBER), Step::Open], NONE, "1"),
        row("control: value stored", &[Step::Open], VALUE, "1"),
    ];
    table(&WAYS, taking_in, &rows).await;
}

#[tokio::test]
async fn a_get_after_the_folder_changes_owner_answers_the_value_as_stored() {
    let rows = [
        row("value removed", &[Step::Erase(MEMBER), Step::FolderOwner("bob")], NONE, "1"),
        row("control: value stored", &[Step::FolderOwner("bob")], VALUE, "1"),
    ];
    table(&WAYS, plain, &rows).await;
}

#[tokio::test]
async fn a_get_after_the_folder_names_another_reader_answers_the_value_as_stored() {
    let rows = [
        row("value removed", &[Step::Erase(MEMBER), Step::FolderReader("bob")], NONE, "1"),
        row("control: value stored", &[Step::FolderReader("bob")], VALUE, "1"),
    ];
    table(&WAYS, named_reader, &rows).await;
}

#[tokio::test]
async fn a_get_after_the_object_is_deleted_answers_from_the_store() {
    let rows =
        [row("deleted", &[Step::Delete, Step::Open], NONE, NONE), row("control: kept", &[Step::Open], VALUE, "1")];
    table(&WAYS, plain, &rows).await;
}

#[tokio::test]
async fn a_get_after_another_principal_stores_the_object_anew_answers_from_the_store() {
    let rows = [
        row("another value", &[Step::Delete, Step::Recreate(Some(OTHER)), Step::Open], OTHER, "2"),
        row("no value", &[Step::Delete, Step::Recreate(None), Step::Open], NONE, "2"),
        row("control: kept", &[Step::Open], VALUE, "1"),
    ];
    table(&WAYS, plain, &rows).await;
}

#[tokio::test]
async fn a_shared_value_under_a_folder_opened_during_the_call_is_answered_as_stored() {
    let mut wrong = Vec::new();
    for b in backends() {
        for way in WAYS {
            for (name, during, want) in [
                ("removed", &[Step::Shared(None), Step::Open][..], NONE),
                ("replaced", &[Step::Shared(Some(OTHER)), Step::Open][..], OTHER),
                ("control: kept", &[Step::Open][..], VALUE),
            ] {
                let w = World::new(b.store.clone(), way, false).await;
                put(&w.fx, &w.o, json!({ MEMBER: null })).await;
                let keep = format!("{}/{{id}}:keep", w.fx.root);
                deploy_declarer(&w.fx, &keep);
                set_props(&w.fx, &keep, vec![prop(MEMBER, "shared", PUBLIC, OWNER)]);
                let wrote = w.fx.run("alice", "run", &format!("set {MEMBER} {VALUE}"));
                assert!(wrote == ["ok"], "setup: shared value");
                let out = w.on_object("bob", &[get(MEMBER)], &[(0, during)]).await;
                if out[0] != want {
                    wrong.push(format!("[{}] {way:?} {name}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A refused `get` settles nothing: the first one the folder allows compares the copy with the store.
#[tokio::test]
async fn a_refused_get_leaves_the_first_allowed_one_to_answer_as_stored() {
    let mut wrong = Vec::new();
    for b in backends() {
        for way in WAYS {
            for (name, during, want) in [
                ("value removed", &[Step::Erase(MEMBER), Step::Open][..], NONE),
                ("control: value stored", &[Step::Open][..], VALUE),
            ] {
                let w = World::new(b.store.clone(), way, false).await;
                let out = w.on_object("bob", &[get(MEMBER), get(MEMBER)], &[(1, during)]).await;
                assert!(out[0] == NONE, "[{}] {way:?} {name}: the first get is refused", b.name);
                if out[1] != want {
                    wrong.push(format!("[{}] {way:?} {name}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// Control: once a `get` was allowed, a folder that closes is followed, and the loaded value answers again when it
/// opens.
#[tokio::test]
async fn after_an_allowed_get_the_loaded_value_stands_whenever_the_folder_allows() {
    let mut wrong = Vec::new();
    for b in backends() {
        for way in WAYS {
            let w = World::new(b.store.clone(), way, false).await;
            w.apply(&[Step::Open]).await;
            let ops = [get(MEMBER), get(MEMBER), get(MEMBER)];
            let changes: [(usize, &[Step]); 2] = [(1, &[Step::Erase(MEMBER), Step::Close]), (2, &[Step::Open])];
            let out = w.on_object("bob", &ops, &changes).await;
            for (i, want) in [VALUE, NONE, VALUE].into_iter().enumerate() {
                if out[i] != want {
                    wrong.push(format!("[{}] {way:?}: get {i}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// Control: what the call wrote answers from its own writes.
#[tokio::test]
async fn the_calls_own_write_answers_after_the_policy_above_changes() {
    let mut wrong = Vec::new();
    for b in backends() {
        for own_policy in [false, true] {
            let ways: &[(Rule, bool)] = if own_policy { &WAYS } else { &ANCHOR };
            for &way in ways {
                for (name, during) in [
                    ("opened", &[Step::Erase(MEMBER), Step::Open][..]),
                    ("policy removed", &[Step::Erase(MEMBER), Step::RemovePolicy][..]),
                    ("object deleted", &[Step::Delete, Step::Open][..]),
                ] {
                    let mut w = nested(World::new(b.store.clone(), way, false).await).await;
                    if own_policy {
                        w = taking_in(w).await;
                    }
                    let ops = [format!("set {MEMBER} {MINE}"), get(MEMBER)];
                    let out = w.on_object("bob", &ops, &[(1, during)]).await;
                    assert!(out[0] == "ok", "[{}] {way:?} {name}: the write", b.name);
                    if out[1] != MINE {
                        wrong.push(format!("[{}] {way:?} {name} own_policy={own_policy}", b.name));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The script verb `both`, which may compose `child`.
fn register_composer(fx: &Fx, child: &str) {
    let mut outer = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
    outer.granted_data = true;
    outer.imports = vec!["rest-act:plugin/object@0.1.0".to_string()];
    outer.granted_compose = true;
    outer.allowed_calls = std::iter::once(child.to_string()).collect();
    outer.limits.wall_clock_ms = 60_000;
    fx.exec.register_native_verb(&format!("{}/{{id}}:both", fx.root), outer, script());
}

/// A composed call writes the object: before the first `get` the new value answers, after it the loaded one.
#[tokio::test]
async fn a_composed_write_shows_when_it_comes_before_the_first_get() {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let w = World::new(b.store.clone(), (Rule::Anchor, true), atomic).await;
            w.apply(&[Step::Open]).await;
            let child = format!("{}:run", w.o);
            register_composer(&w.fx, &child);

            let out = w.fx.run("bob", "both", &format!("child {child} set {MEMBER} {OTHER}\nget {MEMBER}"));
            assert!(out[0] == "ok", "[{}] atomic={atomic}: the composed write", b.name);
            if out[1] != OTHER {
                wrong.push(format!("[{}] atomic={atomic}: written before the first get", b.name));
            }

            put(&w.fx, &w.o, json!({ MEMBER: VALUE })).await;
            let ops = format!("get {MEMBER}\nchild {child} set {MEMBER} {OTHER}\nget {MEMBER}");
            let out = w.fx.run("bob", "both", &ops);
            assert!(out[1] == "ok", "[{}] atomic={atomic}: the composed write", b.name);
            if out[0] != VALUE || out[2] != VALUE {
                wrong.push(format!("[{}] atomic={atomic}: written after the first get", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// Control: a property that was the same at the first `get` stays with the copy, whatever else changed by then.
#[tokio::test]
async fn an_unchanged_property_stays_with_the_copy() {
    let mut wrong = Vec::new();
    for b in backends() {
        for way in WAYS {
            let w = World::new(b.store.clone(), way, false).await;
            w.apply(&[Step::Open]).await;
            let changes: [(usize, &[Step]); 2] = [(0, &[Step::Set("x", "2")]), (1, &[Step::Erase(MEMBER)])];
            let out = w.on_object("bob", &[get(MEMBER), get(MEMBER)], &changes).await;
            if out != [VALUE, VALUE] {
                wrong.push(format!("[{}] {way:?}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[tokio::test]
async fn a_property_added_since_the_load_is_answered() {
    let mut wrong = Vec::new();
    for b in backends() {
        for way in WAYS {
            let w = World::new(b.store.clone(), way, false).await;
            w.apply(&[Step::Open]).await;
            let out = w.on_object("bob", &[get("y"), get(MEMBER)], &[(0, &[Step::Set("y", STORED)])]).await;
            if out != [STORED, VALUE] {
                wrong.push(format!("[{}] {way:?}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// Control: `list` decides no `get`.
#[tokio::test]
async fn a_folder_that_lets_anyone_list_adds_no_reader() {
    let rows = [
        row("list opened, value removed", &[Step::Erase(MEMBER), Step::OpenList], NONE, NONE),
        row("list opened", &[Step::OpenList], NONE, NONE),
        row("control: read opened", &[Step::Open], VALUE, "1"),
    ];
    table(&WAYS, plain, &rows).await;
}

#[tokio::test]
async fn a_fault_in_the_comparing_read_answers_unavailable() {
    let mut wrong = Vec::new();
    for b in backends() {
        for way in WAYS {
            let w = World::new(b.store.clone(), way, false).await;
            w.apply(&[Step::Open]).await;
            let before = w.fx.fault.injected();
            let out = w.on_object("bob", &[get(MEMBER)], &[(0, &[Step::FailReads])]).await;
            let fired = w.fx.fault.injected() > before;
            w.fx.fault.heal();
            if !fired || out[0] != "ERR:unavailable" {
                wrong.push(format!("[{}] {way:?}: fault fired={fired}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Kept {
    /// On the object the call is bound to.
    Bound,
    /// In `shared` state, judged by the bound object's properties.
    Shared,
    /// On an object the call holds a write to.
    Held,
}

/// The member's own read rule names its reader in another property, which changes before the folder opens.
#[tokio::test]
async fn a_property_whose_named_reader_changed_is_answered_from_the_store() {
    let mut wrong = Vec::new();
    for b in backends() {
        for kept in [Kept::Bound, Kept::Shared, Kept::Held] {
            let ways: &[(Rule, bool)] = if kept == Kept::Held { &ANCHOR } else { &WAYS };
            for &way in ways {
                for (name, during, want) in [
                    ("reader changed", &[Step::Set("editor", "alice"), Step::Open][..], NONE),
                    ("control: same reader", &[Step::Open][..], VALUE),
                ] {
                    let w = World::new(b.store.clone(), way, kept == Kept::Held).await;
                    let keep = format!("{}/{{id}}:keep", w.fx.root);
                    let scope = if kept == Kept::Shared { "shared" } else { "instance" };
                    put(&w.fx, &w.o, json!({ MEMBER: null })).await;
                    deploy_declarer(&w.fx, &keep);
                    let props =
                        vec![prop(MEMBER, scope, &["prop:editor"], OWNER), prop("editor", "instance", PUBLIC, OWNER)];
                    set_props(&w.fx, &keep, props);
                    put(&w.fx, &w.o, json!({ "editor": "bob" })).await;
                    let wrote = w.fx.run("alice", "run", &format!("set {MEMBER} {VALUE}"));
                    assert!(wrote == ["ok"], "setup: the member's value");
                    let line = match kept {
                        Kept::Held => {
                            let ops = [format!("setat {} note n", w.o), format!("getat {} {MEMBER}", w.o)];
                            w.elsewhere(&ops, &[(1, during)]).await.remove(1)
                        }
                        _ => w.on_object("bob", &[get(MEMBER)], &[(0, during)]).await.remove(0),
                    };
                    if line != want {
                        wrong.push(format!("[{}] {way:?} {kept:?} {name}", b.name));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// `get-at` of an object the call holds a write to.
#[tokio::test]
async fn a_held_object_is_read_as_stored_after_the_policy_above_changes() {
    let mut wrong = Vec::new();
    for b in backends() {
        for own_policy in [false, true] {
            let ways: &[(Rule, bool)] = if own_policy { &WAYS } else { &ANCHOR };
            for &way in ways {
                for (name, write, during, want) in [
                    ("opened, value removed", "note", &[Step::Erase(MEMBER), Step::Open][..], NONE),
                    ("control: opened", "note", &[Step::Open][..], VALUE),
                    ("policy removed, value removed", "note", &[Step::Erase(MEMBER), Step::RemovePolicy][..], NONE),
                    ("control: policy removed", "note", &[Step::RemovePolicy][..], VALUE),
                    ("control: own write", MEMBER, &[Step::Erase(MEMBER), Step::Open][..], MINE),
                ] {
                    let mut w = nested(World::new(b.store.clone(), way, true).await).await;
                    if own_policy {
                        w = taking_in(w).await;
                    }
                    let ops = [format!("setat {} {write} {MINE}", w.o), format!("getat {} {MEMBER}", w.o)];
                    let out = w.elsewhere(&ops, &[(1, during)]).await;
                    assert!(out[0] == "ok", "[{}] {way:?} {name}: the write takes the copy", b.name);
                    if out[1] != want {
                        wrong.push(format!("[{}] {way:?} {name} own_policy={own_policy}", b.name));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A value inherited from a parent the call holds a write to, and a held object that stored its own value since it
/// inherited one.
#[tokio::test]
async fn an_inherited_value_from_a_held_object_is_read_as_stored() {
    let mut wrong = Vec::new();
    for b in backends() {
        for (name, hold_parent, during, want) in [
            ("parent's value removed", true, &[Step::EraseAbove, Step::Open][..], NONE),
            ("control: parent's value stored", true, &[Step::Open][..], VALUE),
            ("own value stored since", false, &[Step::Set(MEMBER, STORED), Step::Open][..], STORED),
            ("control: nothing stored since", false, &[Step::Open][..], VALUE),
        ] {
            for from_bound in [false, true] {
                let mut w = World::new(b.store.clone(), (Rule::Anchor, true), true).await;
                let ws = format!("{}/ws", w.fx.root);
                w.o = format!("{ws}/o");
                let keep = format!("{ws}/{{id}}:keep");
                deploy_declarer(&w.fx, &keep);
                let mut member = prop(MEMBER, "instance", PUBLIC, OWNER);
                member.inherit = true;
                set_props(&w.fx, &keep, vec![member]);
                put(&w.fx, &ws, json!({"x":"1", MEMBER: VALUE})).await;
                put(&w.fx, &w.o, json!({"x":"1"})).await;
                let held = if hold_parent { &ws } else { &w.o };
                let read = match from_bound {
                    true => get(MEMBER),
                    false => format!("getat {} {MEMBER}", w.o),
                };
                let ops = [format!("setat {held} note n"), read];
                let out = match from_bound {
                    // A call bound to the object holds no write to itself.
                    true if !hold_parent => continue,
                    true => w.on_object("bob", &ops, &[(1, during)]).await,
                    false => w.elsewhere(&ops, &[(1, during)]).await,
                };
                assert!(out[0] == "ok", "[{}] {name}: the write takes the copy", b.name);
                if out[1] != want {
                    wrong.push(format!("[{}] {name} from_bound={from_bound}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// Nothing answers from the copy once the object has another owner or policy, not even what is still the same.
#[tokio::test]
async fn an_object_with_another_owner_or_policy_is_read_as_stored_from_then_on() {
    let mut wrong = Vec::new();
    for b in backends() {
        for way in WAYS {
            for (name, first, last) in [
                ("another owner", &[Step::ObjectOwner("carol")][..], NONE),
                ("another policy", &[Step::ObjectPolicy][..], NONE),
                ("control: the same", &[Step::Set("x", "2")][..], VALUE),
            ] {
                let w = World::new(b.store.clone(), way, false).await;
                w.apply(&[Step::Open]).await;
                // By the store: an object of another owner refuses alice's `PUT`.
                let changes: [(usize, &[Step]); 2] = [(0, first), (1, &[Step::Drop(MEMBER)])];
                let out = w.on_object("bob", &[get(MEMBER), get(MEMBER)], &changes).await;
                if out != [VALUE, last] {
                    wrong.push(format!("[{}] {way:?} {name}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// Control: an inherited value the call remembers keeps the decision made on its holder.
#[tokio::test]
async fn a_remembered_inherited_value_answers_for_the_rest_of_the_call() {
    let mut wrong = Vec::new();
    for b in backends() {
        let mut w = World::new(b.store.clone(), (Rule::Anchor, true), false).await;
        let ws = format!("{}/ws", w.fx.root);
        w.o = format!("{ws}/o");
        let keep = format!("{ws}/{{id}}:keep");
        deploy_declarer(&w.fx, &keep);
        let mut member = prop(MEMBER, "instance", PUBLIC, OWNER);
        member.inherit = true;
        set_props(&w.fx, &keep, vec![member]);
        put(&w.fx, &ws, json!({"x":"1", MEMBER: VALUE})).await;
        put(&w.fx, &w.o, json!({"x":"1"})).await;
        w.apply(&[Step::Open]).await;
        let out = w.on_object("bob", &[get(MEMBER), get(MEMBER)], &[(1, &[Step::EraseAbove])]).await;
        if out != [VALUE, VALUE] {
            wrong.push(b.name);
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

pub(super) fn kept_props(scope: &str, member_reads: &[&str], editor_writers: &[&str]) -> Vec<PropertyDefRecord> {
    vec![
        prop(MEMBER, scope, member_reads, OWNER),
        prop("tag", scope, PUBLIC, OWNER),
        prop("editor", "instance", PUBLIC, editor_writers),
    ]
}

/// Where bob's calls find the member, `tag` beside it, and `editor`, which bob may write. The folder is open.
pub(super) async fn declared(w: World, kept: Kept, member_reads: &[&str]) -> World {
    let keep = format!("{}/{{id}}:keep", w.fx.root);
    let scope = if kept == Kept::Shared { "shared" } else { "instance" };
    put(&w.fx, &w.o, json!({ MEMBER: null })).await;
    deploy_declarer(&w.fx, &keep);
    set_props(&w.fx, &keep, kept_props(scope, member_reads, PUBLIC));
    put(&w.fx, &w.o, json!({ "editor": "alice" })).await;
    let wrote = w.fx.run("alice", "run", &format!("set {MEMBER} {VALUE}\nset tag t"));
    assert!(wrote == ["ok", "ok"], "setup: the member and the tag");
    w.apply(&[Step::Open]).await;
    w
}

impl World {
    /// `ops`, each `get <name>` or `set <name> <value>`, as bob on the object, or from another one that holds a
    /// write to it.
    pub(super) async fn kept_ops(&self, kept: Kept, ops: &[&str], changes: &[(usize, &[Step])]) -> Vec<String> {
        if kept != Kept::Held {
            let ops: Vec<String> = ops.iter().map(|l| l.to_string()).collect();
            return self.on_object("bob", &ops, changes).await;
        }
        let there = |l: &&str| l.replacen("get ", &format!("getat {} ", self.o), 1);
        let there = |l: &&str| there(l).replacen("set ", &format!("setat {} ", self.o), 1);
        let there = |l: &&str| there(l).replacen("remove ", &format!("removeat {} ", self.o), 1);
        let ops: Vec<String> = [format!("setat {} note n", self.o)].into_iter().chain(ops.iter().map(there)).collect();
        let changes: Vec<(usize, &[Step])> = changes.iter().map(|(at, steps)| (at + 1, *steps)).collect();
        self.elsewhere(&ops, &changes).await.split_off(1)
    }
}

pub(super) const KEPT: [Kept; 3] = [Kept::Bound, Kept::Shared, Kept::Held];

pub(super) fn ways_of(kept: Kept) -> &'static [(Rule, bool)] {
    if kept == Kept::Held {
        &ANCHOR
    } else {
        &WAYS
    }
}

/// The call names itself the member's reader after its first `get`: the member is answered as stored.
#[tokio::test]
async fn a_property_whose_reader_the_call_wrote_is_answered_as_stored() {
    let (get_member, name_me) = (get(MEMBER), "set editor bob");
    let mut wrong = Vec::new();
    for b in backends() {
        for kept in KEPT {
            let erase: &[Step] = if kept == Kept::Shared { &[Step::Shared(None)] } else { &[Step::Erase(MEMBER)] };
            // Bob writes by the folder's policy, or by the object's own one that takes its readers in.
            let ways = ANCHOR.iter().map(|&w| (w, false)).chain(WAYS.iter().map(|&w| (w, true)));
            for (way, own_policy) in ways {
                for (name, during, want) in [("removed", erase, NONE), ("control: kept", &[], VALUE)] {
                    for at in [1, 2, 3] {
                        let mut w = World::new(b.store.clone(), way, kept == Kept::Held).await;
                        if own_policy {
                            w = taking_in(w).await;
                        }
                        let w = declared(w, kept, &["prop:editor"]).await;
                        let ops = ["get tag", name_me, &get_member, &get_member];
                        let out = w.kept_ops(kept, &ops, &[(at, during)]).await;
                        assert!(out[..2] == ["t", "ok"], "[{}] {way:?} {kept:?}: setup", b.name);
                        let first = if at == 3 { VALUE } else { want };
                        if out[2..] != [first, want] {
                            wrong.push(format!("[{}] {way:?} {kept:?} {name} before op {at}", b.name));
                        }
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A comparison that failed is made again by the next allowed `get`.
#[tokio::test]
async fn a_failed_comparison_leaves_the_next_get_to_answer_as_stored() {
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for kept in KEPT {
            let shared = kept == Kept::Shared;
            let fail = if shared { Step::FailSharedReads } else { Step::FailReads };
            let erase = if shared { Step::Shared(None) } else { Step::Erase(MEMBER) };
            for &way in ways_of(kept) {
                for (name, then, want) in [("removed", &[Step::Heal, erase][..], NONE), ("kept", &[Step::Heal], VALUE)]
                {
                    let w = World::new(b.store.clone(), way, kept == Kept::Held).await;
                    let w = declared(w, kept, PUBLIC).await;
                    let out = w.kept_ops(kept, &[&get_member, &get_member], &[(0, &[fail]), (1, then)]).await;
                    if out != ["ERR:unavailable", want] {
                        wrong.push(format!("[{}] {way:?} {kept:?} {name}", b.name));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// An object the call holds a write to, deleted or changed in any way during the call.
#[tokio::test]
async fn a_held_object_that_changed_is_read_as_stored_from_then_on() {
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for (name, first, want) in [
            ("another owner", &[Step::ObjectOwner("carol")][..], [VALUE, NONE]),
            ("another policy", &[Step::ObjectPolicy], [VALUE, NONE]),
            ("deleted", &[Step::Delete], [NONE, NONE]),
            ("another value", &[Step::Set("x", "2")], [VALUE, NONE]),
            ("control: the same", &[], [VALUE, VALUE]),
        ] {
            let w = World::new(b.store.clone(), ANCHOR[0], true).await;
            w.apply(&[Step::Open]).await;
            let second: &[Step] = if name == "deleted" { &[] } else { &[Step::Drop(MEMBER)] };
            let out = w.kept_ops(Kept::Held, &[&get_member, &get_member], &[(0, first), (1, second)]).await;
            if out != want {
                wrong.push(format!("[{}] {name}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// Two declarations each name a reader, and the call writes one of the two names after the other one changed.
#[tokio::test]
async fn a_property_with_two_named_readers_is_answered_as_stored() {
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for kept in KEPT {
            for lead in ["get tag", "get x"] {
                for (name, during, then, want) in [
                    ("other reader changed", &[Step::Set("viewer", "alice"), Step::Open][..], None, VALUE),
                    (
                        "other reader changed, the write no longer accepted",
                        &[Step::Open][..],
                        Some(&[Step::Set("viewer", "alice"), Step::OpenToRead][..]),
                        NONE,
                    ),
                    ("control: same readers", &[Step::Open][..], None, VALUE),
                ] {
                    let w = World::new(b.store.clone(), ANCHOR[0], kept == Kept::Held).await;
                    let w = declared(w, kept, &["prop:editor", "prop:viewer"]).await;
                    let second = format!("{}/{{id}}:second", w.fx.root);
                    deploy_declarer(&w.fx, &second);
                    set_props(&w.fx, &second, vec![prop("viewer", "instance", PUBLIC, OWNER)]);
                    put(&w.fx, &w.o, json!({ "viewer": "bob" })).await;
                    // Bob may write only once the reader has changed, except where he holds a write already.
                    if kept != Kept::Held {
                        w.apply(&[Step::OpenToRead]).await;
                    }
                    let changes: Vec<(usize, &[Step])> =
                        [Some((1, during)), then.map(|steps| (2, steps))].into_iter().flatten().collect();
                    let out = w.kept_ops(kept, &[lead, "set editor bob", &get_member, &get_member], &changes).await;
                    assert!(out[1] == "ok", "[{}] {kept:?} {name}: setup", b.name);
                    if out[2..] != [want, want] {
                        wrong.push(format!("[{}] {kept:?} {name} after {lead}", b.name));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The call names itself the reader by a compare-and-swap, on an object that its own policy decides and on one that
/// takes its readers in.
#[tokio::test]
async fn a_property_whose_reader_the_call_swapped_is_answered_as_stored() {
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for kept in [Kept::Bound, Kept::Shared] {
            let erase = if kept == Kept::Shared { Step::Shared(None) } else { Step::Erase(MEMBER) };
            for read in [PUBLIC, &["inherited"]] {
                let own = |writers| Step::OwnPolicy { read, writers };
                let let_in = own(&["owner", "sub:bob"]);
                for (name, during, want) in
                    [("removed", &[erase, let_in][..], NONE), ("control: kept", &[let_in][..], VALUE)]
                {
                    for lead in [&["get tag"][..], &[]] {
                        let w = World::new(b.store.clone(), ANCHOR[0], false).await;
                        let w = declared(w, kept, &["prop:editor"]).await;
                        w.apply(&[own(OWNER)]).await;
                        let swap = format!("swap {} editor bob alice", w.o);
                        let ops = [lead, &[swap.as_str(), &get_member, &get_member]].concat();
                        let out = w.kept_ops(kept, &ops, &[(lead.len(), during)]).await;
                        assert!(out[lead.len()] == "ok", "[{}] {kept:?} {read:?} {name}: setup", b.name);
                        if out[lead.len() + 1..] != [want, want] {
                            wrong.push(format!("[{}] {kept:?} {read:?} {name} lead={}", b.name, lead.len()));
                        }
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// After a swap the object is compared with the store, also where nothing above it has a say in who reads it.
#[tokio::test]
async fn an_object_the_call_swapped_a_property_of_is_answered_as_stored() {
    const NAMED: &[&str] = &["owner", "prop:editor"];
    const NAMED_AND_BOB: &[&str] = &["owner", "prop:editor", "sub:bob"];
    const WRITERS: &[&str] = &["owner", "sub:bob"];
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for kept in [Kept::Bound, Kept::Shared] {
            let erase = if kept == Kept::Shared { Step::Shared(None) } else { Step::Erase(MEMBER) };
            let policy = |read, writers| Step::OwnPolicy { read, writers };
            for (way, reads_by, before, change, write) in [
                ("object policy", PUBLIC, policy(NAMED, OWNER), policy(NAMED_AND_BOB, WRITERS), None),
                (
                    "next writer",
                    &["prop:second"][..],
                    policy(PUBLIC, WRITERS),
                    Step::Set("lead", "bob"),
                    Some("set second bob"),
                ),
                ("named reader", &["prop:editor"], policy(PUBLIC, WRITERS), Step::Set("lead", "bob"), None),
            ] {
                // The editor taken off the stored object after the call's writes: it would not take that of `second`.
                for (name, earlier, during, after, want) in [
                    ("removed", None, &[erase, change][..], None, NONE),
                    ("changed", None, &[change], None, VALUE),
                    ("write no longer accepted", None, &[change], Some(Step::Drop("editor")), NONE),
                    ("control: the same", Some(change), &[], None, VALUE),
                ] {
                    if name == "write no longer accepted" && way != "next writer" {
                        continue;
                    }
                    for lead in [&["get tag"][..], &[]] {
                        let w = World::new(b.store.clone(), ANCHOR[0], false).await;
                        let w = declared(w, kept, reads_by).await;
                        let chain = format!("{}/{{id}}:chain", w.fx.root);
                        deploy_declarer(&w.fx, &chain);
                        let writer: &[&str] = if way == "object policy" { PUBLIC } else { &["prop:lead"] };
                        let props = vec![
                            prop("second", "instance", PUBLIC, &["owner", "prop:editor"]),
                            prop("lead", "instance", PUBLIC, OWNER),
                        ];
                        set_props(&w.fx, &chain, props);
                        put(&w.fx, &w.o, json!({ "second": "alice", "lead": "alice" })).await;
                        let scope = if kept == Kept::Shared { "shared" } else { "instance" };
                        let keep = format!("{}/{{id}}:keep", w.fx.root);
                        set_props(&w.fx, &keep, kept_props(scope, reads_by, writer));
                        w.apply(&[before]).await;
                        w.apply(earlier.as_slice()).await;
                        let swap = format!("swap {} editor bob alice", w.o);
                        let mut ops = [lead, &[swap.as_str()]].concat();
                        ops.extend(write);
                        let done = ops.len();
                        ops.extend([get_member.as_str(); 2]);
                        let mut changes = vec![(lead.len(), during)];
                        changes.extend(after.as_ref().map(|step| (done, std::slice::from_ref(step))));
                        let out = w.kept_ops(kept, &ops, &changes).await;
                        let case = format!("[{}] {kept:?} {way} {name} lead={}", b.name, lead.len());
                        assert!(out[lead.len()..done].iter().all(|l| l == "ok"), "{case}: setup");
                        if out[done..] != [want, want] {
                            wrong.push(case);
                        }
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// After a write the object is compared with the store, also where nothing above it has a say in who reads it.
#[tokio::test]
async fn an_object_the_call_wrote_is_answered_as_stored() {
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for kept in KEPT {
            let erase = if kept == Kept::Shared { Step::Shared(None) } else { Step::Erase(MEMBER) };
            // `true`: only on the object the call is bound to.
            for (write, bound_only) in [
                ("set lead bob", true),
                ("subject lead", true),
                ("subjectat {o} lead", false),
                ("setat {o} lead bob", false),
                ("updateat {o} lead bob", false),
            ] {
                if bound_only && kept == Kept::Held {
                    continue;
                }
                for (name, during, want) in [
                    ("removed", &[erase, Step::LeadWriters(PUBLIC)][..], NONE),
                    ("control: kept", &[Step::LeadWriters(PUBLIC)], VALUE),
                ] {
                    let w = World::new(b.store.clone(), ANCHOR[0], kept == Kept::Held).await;
                    let w = declared(w, kept, PUBLIC).await;
                    let declarer = format!("{}/{{id}}:lead", w.folder);
                    deploy_declarer(&w.fx, &declarer);
                    set_props(&w.fx, &declarer, vec![prop("lead", "instance", PUBLIC, OWNER)]);
                    let bob = ["owner", "sub:bob"];
                    let policy = json!({"read":["owner","prop:lead"],"write":bob,"delete":bob});
                    put(&w.fx, &w.o, json!({"lead":"alice","$policy":policy})).await;
                    let write = write.replace("{o}", &w.o);
                    let out = w.kept_ops(kept, &[&get_member, &write, &get_member, &get_member], &[(1, during)]).await;
                    let case = format!("[{}] {kept:?} {} {name}", b.name, write.replace(&w.o, "o"));
                    assert!(out[..2] == [NONE, "ok"], "{case}: setup");
                    if out[2..] != [want, want] {
                        wrong.push(case);
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A removal is a write too, of a property or of the bytes, and a refused write is none: then the object, whose own
/// policy names its readers, is still answered as loaded.
#[tokio::test]
async fn a_removal_counts_as_a_write_and_a_refused_write_does_not() {
    let get_member = get(MEMBER);
    let erase: &[Step] = &[Step::Erase(MEMBER)];
    let mut wrong = Vec::new();
    for b in backends() {
        for (op, took, during, want) in [
            ("remove editor", true, erase, NONE),
            ("remove editor", true, &[], VALUE),
            ("rmbytes", true, erase, NONE),
            ("rmbytes", true, &[], VALUE),
            ("set tag new", false, erase, VALUE),
        ] {
            let w = World::new(b.store.clone(), ANCHOR[0], false).await;
            let w = declared(w, Kept::Bound, PUBLIC).await;
            let (code, _) = w.fx.send("PUT", &w.o, "application/octet-stream", "bytes").await;
            assert!(code.is_success(), "setup: the bytes");
            w.apply(&[Step::OwnPolicy { read: PUBLIC, writers: &["owner", "sub:bob"] }]).await;
            let out = w.kept_ops(Kept::Bound, &["get x", op, &get_member, &get_member], &[(1, during)]).await;
            let case = format!("[{}] {op} erased={}", b.name, !during.is_empty());
            assert!((out[1] == "ok") == took, "{case}: setup");
            if out[2..] != [want, want] {
                wrong.push(case);
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The write was judged by a loaded value that is not the stored one any more, so every other name is the store's.
#[tokio::test]
async fn a_write_judged_by_a_changed_value_leaves_the_other_names_to_the_store() {
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for kept in KEPT {
            for write in ["set lead bob", "updateat {o} lead bob"] {
                if kept == Kept::Held && write.starts_with("updateat") {
                    continue;
                }
                let by_admin = Step::LeadWriters(&["prop:admin"]);
                for (name, during, want) in [
                    ("writer changed", &[Step::Set("admin", "alice"), by_admin][..], NONE),
                    ("control: same writer", &[by_admin][..], VALUE),
                ] {
                    let w = World::new(b.store.clone(), ANCHOR[0], kept == Kept::Held).await;
                    let w = declared(w, kept, PUBLIC).await;
                    deploy_declarer(&w.fx, &format!("{}/{{id}}:lead", w.folder));
                    w.apply(&[Step::LeadWriters(OWNER)]).await;
                    let policy = json!({"read":["owner","prop:lead"],"write":["owner","sub:bob"],"delete":["owner"]});
                    put(&w.fx, &w.o, json!({"lead":"alice","admin":"bob","$policy":policy})).await;
                    let write = write.replace("{o}", &w.o);
                    let out = w.kept_ops(kept, &[&get_member, &write, &get_member, &get_member], &[(1, during)]).await;
                    let case = format!("[{}] {kept:?} {} {name}", b.name, write.replace(&w.o, "o"));
                    assert!(out[..2] == [NONE, "ok"], "{case}: setup");
                    if out[2..] != [want, want] {
                        wrong.push(case);
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The object is absent when the call begins, alice stores it, and the call takes it over with a swap.
#[tokio::test]
async fn an_object_stored_during_the_call_is_read_as_stored_after_a_swap() {
    const ERASED: Step = Step::Shared(None);
    let create = |editor, kept| Step::Create { editor, member: kept == Kept::Bound };
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for (name, kept, first, during, want) in [
            ("reader written before", Kept::Bound, "set editor bob", vec![create("alice", Kept::Bound)], NONE),
            ("control: stored reader", Kept::Bound, "set editor bob", vec![create("bob", Kept::Bound)], VALUE),
            ("reader written before", Kept::Shared, "set editor bob", vec![create("alice", Kept::Shared)], NONE),
            ("control: stored reader", Kept::Shared, "set editor bob", vec![create("bob", Kept::Shared)], VALUE),
            ("removed", Kept::Shared, "get tag", vec![ERASED, create("bob", Kept::Shared)], NONE),
            ("control: kept", Kept::Shared, "get tag", vec![create("bob", Kept::Shared)], VALUE),
        ] {
            let w = World::new(b.store.clone(), ANCHOR[0], false).await;
            let w = declared(w, kept, &["prop:editor"]).await;
            let scope = if kept == Kept::Shared { "shared" } else { "instance" };
            set_props(&w.fx, &format!("{}/{{id}}:keep", w.fx.root), kept_props(scope, &["prop:editor"], OWNER));
            w.apply(&[Step::Delete]).await;
            let swap = format!("swap {} note n m", w.o);
            let out = w.kept_ops(kept, &[first, &swap, &get_member, &get_member], &[(1, &during)]).await;
            let case = format!("[{}] {kept:?} {name}", b.name);
            assert!(!out[0].starts_with("ERR") && out[1] == "ok", "{case}: setup");
            if out[2..] != [want, want] {
                wrong.push(case);
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The object is absent when the call begins: what the call did not write is answered as stored, by the stored object.
#[tokio::test]
async fn an_object_stored_during_the_call_is_answered_as_stored() {
    const CREATE: Step = Step::Create { editor: "alice", member: true };
    const TO_OWNER: Step = Step::OwnPolicy { read: OWNER, writers: &["owner", "sub:bob"] };
    const ABSENT: [&str; 2] = [NONE, NONE];
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for strict in [false, true] {
            for (kept, write) in [(Kept::Bound, None), (Kept::Bound, Some("set note n")), (Kept::Held, None)] {
                for (name, reads, first, second, want) in [
                    ("nobody stores it", PUBLIC, &[][..], &[][..], [ABSENT, ABSENT]),
                    ("may read", PUBLIC, &[CREATE], &[], [["1", VALUE], ["1", VALUE]]),
                    ("may not read", PUBLIC, &[CREATE, TO_OWNER], &[], [ABSENT, ABSENT]),
                    ("may read one of the two", OWNER, &[CREATE], &[], [["1", NONE], ["1", NONE]]),
                    ("stored and deleted", PUBLIC, &[CREATE, Step::Delete], &[], [ABSENT, ABSENT]),
                    ("deleted after a get", PUBLIC, &[CREATE], &[Step::Delete], [["1", VALUE], ABSENT]),
                    ("stored by the caller", PUBLIC, &[Step::CreateElsewhere], &[], [["1", NONE], ["1", NONE]]),
                ] {
                    let w = World::bound(b.store.clone(), ANCHOR[0], kept == Kept::Held, strict).await;
                    let w = declared(w, kept, reads).await;
                    w.apply(&[Step::Delete]).await;
                    let at = usize::from(write.is_some());
                    let mut ops: Vec<&str> = write.into_iter().collect();
                    ops.extend(["get x", &get_member, "get x", &get_member]);
                    let out = w.kept_ops(kept, &ops, &[(at, first), (at + 2, second)]).await;
                    let case = format!("[{}] strict={strict} {kept:?} {write:?} {name}", b.name);
                    assert!(write.is_none() || out[0] == "ok", "{case}: setup");
                    if out[at..] != want.concat() {
                        wrong.push(case);
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The declarations of `kept_props`, where `tag` has a default, which shows only for an `inherit` property.
fn with_default(inherit: bool, tag_reads: &[&str]) -> Vec<PropertyDefRecord> {
    let mut props = kept_props("instance", PUBLIC, PUBLIC);
    let tag = props.iter_mut().find(|p| p.name == "tag").expect("declared");
    tag.default = Some(json!(STORED));
    tag.inherit = inherit;
    tag.acl.read = tag_reads.iter().map(|s| s.to_string()).collect();
    props
}

/// While nothing is stored at the path, the object the call is creating answers with its declared default.
#[tokio::test]
async fn an_object_the_call_creates_answers_with_its_declared_default() {
    const CREATE: Step = Step::Create { editor: "alice", member: true };
    let mut wrong = Vec::new();
    for b in backends() {
        for kept in [Kept::Bound, Kept::Held] {
            for (name, inherit, first, second, x, tag) in [
                ("stored, read and deleted", true, &[CREATE][..], &[Step::Delete][..], "1", STORED),
                ("declared anew", true, &[], &[Step::TagReader], NONE, STORED),
                ("without `inherit`", false, &[], &[], NONE, NONE),
            ] {
                let w = World::new(b.store.clone(), ANCHOR[0], kept == Kept::Held).await;
                let w = declared(w, kept, PUBLIC).await;
                set_props(&w.fx, &format!("{}/{{id}}:keep", w.fx.root), with_default(inherit, PUBLIC));
                w.apply(&[Step::Delete]).await;
                let ops = ["set note n", "get x", "get tag", "get tag"];
                let out = w.kept_ops(kept, &ops, &[(1, first), (3, second)]).await;
                if out != ["ok", x, tag, tag] {
                    wrong.push(format!("[{}] {kept:?} {name}: {out:?}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// As `an_object_stored_during_the_call_is_answered_as_stored`, where the member's readers are named by a property
/// the call wrote before the object was stored.
#[tokio::test]
async fn a_reader_written_before_the_object_is_stored_reads_as_the_stored_object_allows() {
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for strict in [false, true] {
            for (name, during, want) in [
                ("another reader stored", &[Step::Create { editor: "alice", member: false }][..], NONE),
                ("control: the same reader stored", &[Step::Create { editor: "bob", member: false }], VALUE),
                ("control: nobody stores it", &[], VALUE),
            ] {
                let w = World::bound(b.store.clone(), ANCHOR[0], false, strict).await;
                let w = declared(w, Kept::Shared, &["prop:editor"]).await;
                let props = kept_props("shared", &["prop:editor"], OWNER);
                set_props(&w.fx, &format!("{}/{{id}}:keep", w.fx.root), props);
                w.apply(&[Step::Delete]).await;
                let ops = ["set editor bob", &get_member, &get_member];
                let out = w.kept_ops(Kept::Shared, &ops, &[(1, during)]).await;
                let case = format!("[{}] strict={strict} {name}", b.name);
                assert!(out[0] == "ok", "{case}: setup");
                if out[1..] != [want, want] {
                    wrong.push(case);
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The call read the object stored meanwhile, and then takes it over with a swap.
#[tokio::test]
async fn a_swap_after_the_stored_object_was_read_changes_no_answer() {
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for strict in [false, true] {
            for (reads, member) in [(PUBLIC, VALUE), (OWNER, NONE)] {
                let w = World::bound(b.store.clone(), ANCHOR[0], false, strict).await;
                let w = declared(w, Kept::Bound, reads).await;
                w.apply(&[Step::Delete]).await;
                let swap = format!("swap {} note n m", w.o);
                let ops = ["get x", &get_member, &swap, "get note", "get x", &get_member];
                let create = [Step::Create { editor: "alice", member: true }];
                let out = w.kept_ops(Kept::Bound, &ops, &[(0, &create)]).await;
                if out != ["1", member, "ok", "n", "1", member] {
                    wrong.push(format!("[{}] strict={strict} {reads:?}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The call's own swap is no change by another: after a delete a `shared` value is still answered.
#[tokio::test]
async fn a_shared_name_after_a_swap_and_a_delete_is_answered() {
    const BOB: &[&str] = &["owner", "sub:bob"];
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for (name, during, want) in [
            ("value changed", &[Step::Shared(Some(STORED))][..], STORED),
            ("removed", &[Step::Shared(None)], NONE),
            ("nothing changed", &[], VALUE),
        ] {
            let w = World::new(b.store.clone(), ANCHOR[0], false).await;
            let w = declared(w, Kept::Shared, PUBLIC).await;
            // The swap takes bob's own reading of the object away.
            let policy = json!({"read":["owner","prop:lead"],"write":BOB,"delete":BOB});
            put(&w.fx, &w.o, json!({"lead":"bob","$policy":policy})).await;
            let swap = format!("swap {} lead carol bob", w.o);
            let out = w.kept_ops(Kept::Shared, &[&swap, "delete", &get_member, &get_member], &[(1, during)]).await;
            assert!(out[..2] == ["ok", "ok"], "[{}] {name}: setup: {:?}", b.name, &out[..2]);
            if out[2..] != [want, want] {
                wrong.push(format!("[{}] {name}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A `shared` value read after the call deleted the object, which let it delete and not read.
#[tokio::test]
async fn a_shared_name_after_a_delete_is_read_as_the_stored_object_allows() {
    const BOB: &[&str] = &["owner", "sub:bob"];
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for (name, during, want) in [
            ("policy and value changed", &[Step::Deleters(OWNER), Step::Shared(Some(STORED))][..], NONE),
            ("policy changed", &[Step::Deleters(OWNER)], NONE),
            ("removed", &[Step::Shared(None)], NONE),
            ("control: value changed", &[Step::Shared(Some(STORED))], STORED),
            ("control: nothing changed", &[], VALUE),
        ] {
            let w = World::new(b.store.clone(), ANCHOR[0], false).await;
            let w = declared(w, Kept::Shared, PUBLIC).await;
            w.apply(&[Step::Deleters(BOB)]).await;
            let ops = [&get_member, "delete", &get_member, &get_member];
            let out = w.kept_ops(Kept::Shared, &ops, &[(1, during)]).await;
            assert!(out[..2] == [NONE, "ok"], "[{}] {name}: setup", b.name);
            if out[2..] != [want, want] {
                wrong.push(format!("[{}] {name}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The `shared` value of an object the call deleted, bound or held, whose rule admits or refuses the caller.
#[tokio::test]
async fn a_shared_name_of_a_deleted_object_is_judged_by_what_is_stored_since() {
    const BOB: &[&str] = &["owner", "sub:bob"];
    const NAMED: &[&str] = &["prop:editor"];
    const TO_BOB: &[Step] = &[Step::OwnPolicy { read: PUBLIC, writers: OWNER }, Step::Set("editor", "bob")];
    let mut wrong = Vec::new();
    for b in backends() {
        for held in [false, true] {
            for (name, reads, during, want) in [
                ("policy changed", PUBLIC, &[Step::Deleters(OWNER)][..], NONE),
                ("the caller becomes the editor", NAMED, TO_BOB, VALUE),
                ("control: nothing changed", PUBLIC, &[], VALUE),
                ("control: no editor", NAMED, &[], NONE),
            ] {
                let w = World::new(b.store.clone(), ANCHOR[0], held).await;
                let w = declared(w, Kept::Shared, reads).await;
                w.apply(&[Step::Deleters(BOB)]).await;
                let out = if held {
                    let read = format!("getat {} {MEMBER}", w.o);
                    w.elsewhere(&[format!("deleteat {}", w.o), read.clone(), read], &[(1, during)]).await
                } else {
                    w.on_object("bob", &["delete".to_string(), get(MEMBER), get(MEMBER)], &[(1, during)]).await
                };
                assert!(out[0] == "ok", "[{}] held={held} {name}: setup", b.name);
                // `get-at` answers nothing for a path the call deleted.
                let want = if held { NONE } else { want };
                if out[1..] != [want, want] {
                    wrong.push(format!("[{}] held={held} {name}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A call it composed writes the object: what the caller loaded still answers and is still what judges its reads, where
/// the object's own policy names its readers and the caller wrote nothing itself.
#[tokio::test]
async fn a_composed_write_gives_the_caller_nothing_it_had_not_loaded() {
    let mut wrong = Vec::new();
    for b in backends() {
        let w = World::new(b.store.clone(), ANCHOR[0], false).await;
        let w = declared(w, Kept::Bound, &["prop:editor"]).await;
        w.apply(&[Step::OwnPolicy { read: PUBLIC, writers: &["owner", "sub:bob"] }]).await;
        let child = format!("{}:run", w.o);
        register_composer(&w.fx, &child);
        let swap = format!("swap {} editor bob alice", w.o);
        for write in ["set editor bob", swap.as_str()] {
            let ops = format!("child {child} {write}\nget editor\nget {MEMBER}\nchild {child} get {MEMBER}");
            let out = w.fx.run("bob", "both", &ops);
            if out != ["ok", "alice", NONE, VALUE] {
                wrong.push(format!("[{}] {}", b.name, write.replace(&w.o, "o")));
            }
            w.apply(&[Step::Set("editor", "alice")]).await;
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A fault in a comparison made again is answered, and the next `get` compares once more.
#[tokio::test]
async fn a_fault_in_a_repeated_comparison_answers_unavailable() {
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for kept in KEPT {
            let shared = kept == Kept::Shared;
            let fail = if shared { Step::FailSharedReads } else { Step::FailReads };
            let erase = if shared { Step::Shared(None) } else { Step::Erase(MEMBER) };
            for (name, then, want) in [("removed", &[Step::Heal, erase][..], NONE), ("kept", &[Step::Heal], VALUE)] {
                let w = World::new(b.store.clone(), ANCHOR[0], kept == Kept::Held).await;
                let w = declared(w, kept, &["prop:editor"]).await;
                let ops = ["get tag", "set editor bob", &get_member, &get_member];
                let out = w.kept_ops(kept, &ops, &[(2, &[fail]), (3, then)]).await;
                if out != ["t", "ok", "ERR:unavailable", want] {
                    wrong.push(format!("[{}] {kept:?} {name}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// Reads of the object's row and of the row of `shared` values that one and ten `get`s of the member make after a write.
#[tokio::test]
async fn a_comparison_is_repeated_only_where_the_call_wrote_a_named_reader() {
    let mut wrong = Vec::new();
    for b in backends() {
        for kept in [Kept::Bound, Kept::Shared] {
            // `own`: the object's own policy names its readers.
            for (own, reads_by, write, [one, ten]) in [
                (false, PUBLIC, "set editor bob", [1, 1]),
                (false, &["prop:editor"][..], "set editor bob", [1, 10]),
                (false, PUBLIC, "set note n", [1, 1]),
                (true, PUBLIC, "get tag", [0, 0]),
                (true, PUBLIC, "set note n", [1, 1]),
                (true, &["prop:editor"], "set editor bob", [1, 10]),
                (true, PUBLIC, "swap", [1, 1]),
                (true, &["prop:editor"], "swap", [1, 10]),
            ] {
                for (gets, want) in [(1, one), (10, ten)] {
                    let w = World::new(b.store.clone(), ANCHOR[0], false).await;
                    let w = declared(w, kept, reads_by).await;
                    if own {
                        w.apply(&[Step::OwnPolicy { read: PUBLIC, writers: &["owner", "sub:bob"] }]).await;
                    }
                    let first = if write == "swap" { format!("swap {} editor bob alice", w.o) } else { write.into() };
                    let ops = vec![get(MEMBER); gets];
                    let verb = format!("{}:run", w.o);
                    let (reads, _, out) = window_log(&w.fx, &verb, "bob", &[first], &ops, || {});
                    let case = format!("[{}] {kept:?} own={own} {reads_by:?} after {write} x{gets}", b.name);
                    assert!(out.iter().all(|l| l == VALUE), "{case}: the reads answer");
                    let made = |key: &str| reads.iter().filter(|p| *p == key).count();
                    let (row, shared) = (made(&w.o), made(&w.shared_key()));
                    if (row, shared) != (want, if kept == Kept::Shared { want } else { 0 }) {
                        wrong
                            .push(format!("{case}: {row} reads of the object, {shared} of shared values, want {want}"));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong counts: {wrong:#?}");
}

/// The call wrote to the object, so a repeated comparison that finds any difference sends every other name to the store.
#[tokio::test]
async fn a_repeated_comparison_that_finds_a_difference_moves_every_name_to_the_store() {
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for kept in [Kept::Bound, Kept::Held] {
            let policy = Step::OwnPolicy { read: PUBLIC, writers: &["owner", "sub:bob"] };
            for (name, during, want) in [
                ("another policy", &[Step::Set("tag", "new"), policy][..], "new"),
                ("another value", &[Step::Set("tag", "new")], "new"),
                ("control: the same", &[], "t"),
            ] {
                let w = World::new(b.store.clone(), ANCHOR[0], kept == Kept::Held).await;
                let w = declared(w, kept, &["prop:editor"]).await;
                let ops = ["get tag", "set editor bob", &get_member, "get tag"];
                let out = w.kept_ops(kept, &ops, &[(2, during)]).await;
                if out[..2] != ["t", "ok"] || out[3] != want {
                    wrong.push(format!("[{}] {kept:?} {name}: {:?}", b.name, out[3]));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[tokio::test]
async fn a_value_whose_named_reader_changes_is_answered_as_stored() {
    const TO_BOB: Step = Step::Set("editor", "bob");
    const UNRELATED: Step = Step::Set("x", "2");
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for kept in KEPT {
            let member = kept != Kept::Shared;
            let stored_by = |editor| Step::Create { editor, member };
            for (name, editor, absent, during, want) in [
                ("the caller becomes the editor", "alice", false, TO_BOB, VALUE),
                ("stored with the caller as editor", "alice", true, stored_by("bob"), VALUE),
                ("the caller is no longer the editor", "bob", false, Step::Set("editor", "alice"), NONE),
                ("control: the editor stays", "alice", false, UNRELATED, NONE),
                ("control: the caller stays the editor", "bob", false, UNRELATED, VALUE),
                ("control: stored with another editor", "alice", true, stored_by("alice"), NONE),
            ] {
                let w = World::new(b.store.clone(), ANCHOR[0], kept == Kept::Held).await;
                let w = declared(w, kept, &["prop:editor"]).await;
                w.apply(&[Step::Set("editor", editor)]).await;
                if absent {
                    w.apply(&[Step::Delete]).await;
                }
                let out = w.kept_ops(kept, &[&get_member, &get_member], &[(0, &[during])]).await;
                if out != [want, want] {
                    wrong.push(format!("[{}] {kept:?} {name}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The member is kept in the `shared` state of another definition than the bound verb's.
#[tokio::test]
async fn another_definitions_shared_value_whose_named_reader_changes_is_answered_as_stored() {
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for kept in [Kept::Bound, Kept::Held] {
            let stored_by = |editor| Step::Create { editor, member: false };
            for (name, editor, absent, during, want) in [
                ("the caller becomes the editor", "alice", false, Step::Set("editor", "bob"), VALUE),
                ("stored with the caller as editor", "alice", true, stored_by("bob"), VALUE),
                ("the caller is no longer the editor", "bob", false, Step::Set("editor", "alice"), NONE),
                ("control: the editor stays", "alice", false, Step::Set("x", "2"), NONE),
                ("control: the caller stays the editor", "bob", false, Step::Set("x", "2"), VALUE),
                ("control: stored with another editor", "alice", true, stored_by("alice"), NONE),
            ] {
                let w = World::new(b.store.clone(), ANCHOR[0], kept == Kept::Held).await;
                put(&w.fx, &w.o, json!({ MEMBER: null })).await;
                declare(&w.fx, &route(&w.fx, At::Literal), "shared", false, &["prop:editor"], OWNER);
                let mut shared = Attrs::new();
                shared.insert(MEMBER.to_string(), Value::from(VALUE));
                w.fx.st.store.put_attrs(&format!("@shared/{}", w.o), &shared).expect("write");
                w.apply(&[Step::Set("editor", editor), Step::Open]).await;
                if absent {
                    w.apply(&[Step::Delete]).await;
                }
                let out = w.kept_ops(kept, &[&get_member], &[(0, &[during])]).await;
                if out != [want] {
                    wrong.push(format!("[{}] {kept:?} {name}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[tokio::test]
async fn an_inherit_property_of_the_bound_object_is_answered_as_stored() {
    const CREATE: Step = Step::Create { editor: "alice", member: false };
    const OWN: Step = Step::Set(MEMBER, MINE);
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for (name, child, parent, during, want) in [
            ("stored during the call", false, true, &[CREATE][..], VALUE),
            ("control: nothing stored", false, true, &[][..], NONE),
            ("own value in place of the parent's", true, true, &[OWN][..], MINE),
            ("control: the parent's value", true, true, &[][..], VALUE),
            ("own value in place of the default", true, false, &[OWN][..], MINE),
            ("control: the default", true, false, &[][..], STORED),
        ] {
            let mut w = World::new(b.store.clone(), ANCHOR[0], false).await;
            let ws = format!("{}/ws", w.fx.root);
            w.o = format!("{ws}/o");
            let keep = format!("{ws}/{{id}}:keep");
            deploy_declarer(&w.fx, &keep);
            let mut member = prop(MEMBER, "instance", PUBLIC, OWNER);
            member.inherit = true;
            member.default = Some(json!(STORED));
            set_props(&w.fx, &keep, vec![member]);
            let above = if parent { json!({"x":"1", MEMBER: VALUE}) } else { json!({"x":"1"}) };
            put(&w.fx, &ws, above).await;
            if child {
                put(&w.fx, &w.o, json!({"x":"1"})).await;
            }
            w.apply(&[Step::Open]).await;
            let out = w.on_object("bob", std::slice::from_ref(&get_member), &[(0, during)]).await;
            if out != [want] {
                wrong.push(format!("[{}] {name}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// Control: `get-at` of the bound path answers a name the call wrote from its write.
#[tokio::test]
async fn a_get_at_of_the_bound_path_answers_the_calls_own_write() {
    let mut wrong = Vec::new();
    for b in backends() {
        let w = World::new(b.store.clone(), ANCHOR[0], false).await;
        let ops = [format!("set {MEMBER} {MINE}"), format!("getat {} {MEMBER}", w.o)];
        let out = w.on_object("bob", &ops, &[(1, &[Step::Erase(MEMBER), Step::Open])]).await;
        assert!(out[0] == "ok", "[{}]: the write", b.name);
        if out[1] != MINE {
            wrong.push(b.name);
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[tokio::test]
async fn a_held_object_shows_what_is_stored_since_in_place_of_nothing_or_a_default() {
    let mut wrong = Vec::new();
    for b in backends() {
        for (name, read, during, want) in [
            ("a name added", "get y", &[Step::Set("y", STORED)][..], STORED),
            ("control: no such name", "get y", &[][..], NONE),
            ("a value in place of the default", "get tag", &[Step::Set("tag", MINE)][..], MINE),
            ("control: the default", "get tag", &[][..], STORED),
        ] {
            let w = World::new(b.store.clone(), ANCHOR[0], true).await;
            let w = declared(w, Kept::Held, PUBLIC).await;
            set_props(&w.fx, &format!("{}/{{id}}:keep", w.fx.root), with_default(true, PUBLIC));
            w.apply(&[Step::Drop("tag")]).await;
            let out = w.kept_ops(Kept::Held, &[read], &[(0, during)]).await;
            if out != [want] {
                wrong.push(format!("[{}] {name}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// What the parent's copy lacks for the child to get its value.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Lacks {
    Value,
    /// Nothing is stored at the parent.
    Parent,
    /// The parent's copy has the value, and names another reader of it.
    Reader,
}

/// What the child shows while its parent gives nothing.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fallback {
    Nothing,
    FartherParent,
    Default,
}

#[tokio::test]
async fn a_held_parent_that_gave_no_value_is_read_as_stored() {
    let mut wrong = Vec::new();
    for b in backends() {
        for lacks in [Lacks::Value, Lacks::Parent, Lacks::Reader] {
            for fallback in [Fallback::Nothing, Fallback::FartherParent, Fallback::Default] {
                for (from_bound, changes) in [(false, true), (false, false), (true, true), (true, false)] {
                    let mut w = World::new(b.store.clone(), (Rule::Anchor, true), true).await;
                    let ws = format!("{}/ws", w.fx.root);
                    w.o = format!("{ws}/o");
                    let keep = format!("{ws}/{{id}}:keep");
                    deploy_declarer(&w.fx, &keep);
                    let reads = if lacks == Lacks::Reader { &["prop:editor"][..] } else { PUBLIC };
                    let mut member = prop(MEMBER, "instance", reads, OWNER);
                    member.inherit = true;
                    member.default = (fallback == Fallback::Default).then(|| json!(STORED));
                    set_props(&w.fx, &keep, vec![member]);
                    // The child's own `editor` lets the default show where the rule names its reader.
                    put(&w.fx, &w.o, json!({"x":"1","editor":"bob"})).await;
                    match lacks {
                        Lacks::Value => put(&w.fx, &ws, json!({"x":"1"})).await,
                        Lacks::Parent => assert!(stored(&w.fx, &ws).is_empty(), "setup: no parent"),
                        Lacks::Reader => put(&w.fx, &ws, json!({"x":"1","editor":"alice", MEMBER: VALUE})).await,
                    }
                    if fallback == Fallback::FartherParent {
                        put(&w.fx, &w.fx.root, json!({"editor":"bob", MEMBER: OTHER})).await;
                    }
                    w.apply(&[Step::Open]).await;
                    let during: &[Step] = match (changes, lacks) {
                        (false, _) => &[],
                        (true, Lacks::Reader) => &[Step::SetAbove("editor", "bob")],
                        (true, _) => &[Step::SetAbove(MEMBER, VALUE)],
                    };
                    let want = match (changes, fallback) {
                        (true, _) => VALUE,
                        (false, Fallback::Nothing) => NONE,
                        (false, Fallback::FartherParent) => OTHER,
                        (false, Fallback::Default) => STORED,
                    };
                    let read = match from_bound {
                        true => get(MEMBER),
                        false => format!("getat {} {MEMBER}", w.o),
                    };
                    let ops = [format!("setat {ws} note n"), read];
                    let out = match from_bound {
                        true => w.on_object("bob", &ops, &[(1, during)]).await,
                        false => w.elsewhere(&ops, &[(1, during)]).await,
                    };
                    assert!(out[0] == "ok", "[{}] {lacks:?} {fallback:?}: the write takes the copy", b.name);
                    if out[1] != want {
                        wrong.push(format!(
                            "[{}] {lacks:?} {fallback:?} from_bound={from_bound} changes={changes}",
                            b.name
                        ));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The object's own policy in the copy refuses the caller, on an object the call wrote.
#[tokio::test]
async fn an_object_the_call_wrote_is_answered_as_its_stored_policy_allows() {
    const WRITERS: &[&str] = &["owner", "sub:bob"];
    const ADMITS: Step = Step::OwnPolicy { read: PUBLIC, writers: WRITERS };
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for (kept, atomic) in [(Kept::Bound, false), (Kept::Bound, true), (Kept::Held, true)] {
            for (name, during, want) in [
                ("the stored policy admits the caller", &[ADMITS][..], VALUE),
                ("another value stored since", &[Step::Set(MEMBER, STORED), ADMITS][..], STORED),
                ("control: the policy stays", &[][..], NONE),
            ] {
                let w = World::new(b.store.clone(), WAYS[1], atomic).await;
                w.apply(&[Step::OwnPolicy { read: OWNER, writers: WRITERS }]).await;
                let out = match kept {
                    Kept::Held => w.kept_ops(kept, &[&get_member], &[(0, during)]).await,
                    _ => {
                        let ops = ["set note n".to_string(), get_member.clone()];
                        let mut out = w.on_object("bob", &ops, &[(1, during)]).await;
                        assert!(out[0] == "ok", "[{}] {name}: setup write", b.name);
                        out.split_off(1)
                    }
                };
                if out != [want] {
                    wrong.push(format!("[{}] {kept:?} atomic={atomic} {name}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// Somebody stores the object, closed to bob by its own policy, and changes the shared value.
const STORED_CLOSED: &[Step] = &[
    Step::Shared(Some(STORED)),
    Step::Create { editor: "alice", member: false },
    Step::OwnPolicy { read: OWNER, writers: OWNER },
];

/// A call of bob's, who finds the object absent, where the member is `shared`.
async fn absent_with_shared(store: Arc<dyn Store>, atomic: bool) -> World {
    let w = World::new(store, ANCHOR[0], atomic).await;
    let w = declared(w, Kept::Shared, PUBLIC).await;
    w.apply(&[Step::Delete]).await;
    w
}

#[tokio::test]
async fn a_shared_value_of_an_object_stored_closed_before_the_read_is_not_answered() {
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for (read, kept) in [("get", Kept::Bound), ("get-at", Kept::Bound), ("get-at", Kept::Held)] {
            for (name, during, want) in
                [("stored closed", STORED_CLOSED, NONE), ("control: nothing stored", &[][..], VALUE)]
            {
                let w = absent_with_shared(b.store.clone(), kept == Kept::Held).await;
                let out = match (read, kept) {
                    ("get-at", Kept::Bound) => {
                        let ops = [format!("getat {} {MEMBER}", w.o)];
                        w.on_object("bob", &ops, &[(0, during)]).await
                    }
                    _ => w.kept_ops(kept, &[&get_member], &[(0, during)]).await,
                };
                if out != [want] {
                    wrong.push(format!("[{}] {read} {kept:?} {name}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// As above, with the object stored after the call asked whether it is there and before it reads the shared value.
#[tokio::test]
async fn a_shared_value_of_an_object_stored_closed_during_the_read_is_not_answered() {
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for read in ["get", "get-at"] {
            for (name, during) in [("stored closed", STORED_CLOSED), ("control: nothing stored", &[][..])] {
                let w = absent_with_shared(b.store.clone(), false).await;
                let (reached_tx, reached) = std::sync::mpsc::channel();
                let (go, go_rx) = std::sync::mpsc::channel::<()>();
                let hook = Box::new(move || {
                    let _ = reached_tx.send(());
                    let _ = go_rx.recv_timeout(Duration::from_secs(30));
                });
                hooks::once_at(Point::AbsentShared, &w.o, MEMBER, hook);
                let pattern = format!("{}/{{id}}", w.folder);
                // A bound `get` reads the store again once the shared value differs from the copy.
                let (call, want) = match read {
                    "get" => {
                        let input = [w.fx.hold(), get_member.clone()];
                        let begin = || start(&w.fx, &pattern, &w.o, "bob", &input);
                        let change = || w.apply(&[Step::Shared(Some(MINE))]);
                        (at_gate(&w.fx, &w.fx.gate(), begin, change).await.0, MINE)
                    }
                    _ => {
                        let input = [format!("getat {} {MEMBER}", w.o)];
                        (start(&w.fx, &pattern, &w.o, "bob", &input), VALUE)
                    }
                };
                assert!(reached.recv_timeout(Duration::from_secs(60)).is_ok(), "the hook did not fire");
                let parked = Instant::now();
                w.apply(during).await;
                assert_still_parked(parked);
                let _ = go.send(());
                let (_ended, out) = call.end();
                let want = if during.is_empty() { want } else { NONE };
                if out.last().map(String::as_str) != Some(want) {
                    wrong.push(format!("[{}] {read} {name}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}
