//! A value a running call reads from the store is judged by the object as it is stored, with the call's own writes
//! on it, where the stored object would still take each of them from this caller (ADR-0080). `$policy` and
//! `$owner` always come from the store.
//!
//! Every case holds the call on a gate read or a test seam, so no case depends on timing. Each table runs on every
//! store and reports all its wrong answers at once, without printing what a read returned.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::store::{Attrs, Store};
use crate::tests::grants_tests::backends;
use crate::tests::running_read_rules_case_tests::{declare, deploy_declarer, route, set_props, At, OTHER};
use crate::tests::running_read_rules_change_tests::{prop, window_log};
use crate::tests::running_read_rules_moment_tests::{at_gate, start, Call};
use crate::tests::running_read_rules_policy_tests::{
    above, declared, get, kept_props, put, rewrite, taking_in, Kept, Step, World, ANCHOR, KEPT, OWNER, PUBLIC, STORED,
    WAYS,
};
use crate::tests::running_read_rules_tests::{principal, Cfg, Fx, MEMBER, NONE, VALUE};
use crate::tests::set_subject_tests as guest;
use crate::wasm_exec::inherit_test_hooks::{self as hooks, Point};
use crate::wasm_exec::{NativeCtx, NativeVerbSpec, VerbKind};

const BOB: &[&str] = &["owner", "sub:bob"];
const NAMED: &[&str] = &["prop:editor"];
/// How long a change made between two reads may hold them up before the reads go on without it.
const PAUSE: Duration = Duration::from_millis(300);
/// How long a call that must not wait for itself may take.
const LIMIT: Duration = Duration::from_secs(20);

/// The object's own policy lets anyone read and bob write.
const OPEN_OWN: Step = Step::OwnPolicy { read: PUBLIC, writers: BOB };
/// The object's own policy lets only alice read and write.
const CLOSED_OWN: Step = Step::OwnPolicy { read: OWNER, writers: OWNER };

fn shared_value(value: &str) -> Attrs {
    let mut shared = Attrs::new();
    shared.insert(MEMBER.to_string(), Value::from(value));
    shared
}

/// The member declared `shared` at the object's own path, which is another definition than the verb's own, with
/// its value stored.
fn another_definitions(w: &World, read: &[&str]) {
    declare(&w.fx, &route(&w.fx, At::Literal), "shared", false, read, OWNER);
    w.fx.st.store.put_attrs(&format!("@shared/{}", w.o), &shared_value(VALUE)).expect("write");
}

/// The folder open, the member another definition's.
async fn foreign_world(store: Arc<dyn Store>, read: &[&str], held: bool) -> World {
    let w = World::new(store, ANCHOR[0], held).await;
    put(&w.fx, &w.o, json!({ MEMBER: null })).await;
    another_definitions(&w, read);
    w.apply(&[Step::Open]).await;
    w
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Via {
    /// `get` on the bound object.
    Get,
    /// `get-at` of an object the call did not write.
    GetAt,
    /// `get-at` of an object the call holds a write to.
    Held,
}

const VIAS: [Via; 3] = [Via::Get, Via::GetAt, Via::Held];

impl Via {
    fn read(self, w: &World) -> String {
        match self {
            Via::Get => get(MEMBER),
            _ => format!("getat {} {MEMBER}", w.o),
        }
    }
}

/// Runs `ops` as bob, on the object for `Via::Get` and from another object for the rest, with `changes[i]` made
/// before `ops[i]`.
async fn run_via(w: &World, via: Via, ops: &[String], changes: &[(usize, &[Step])]) -> Vec<String> {
    if via == Via::Get {
        return w.on_object("bob", ops, changes).await;
    }
    let held = via == Via::Held;
    let first = held.then(|| format!("setat {} note n", w.o));
    let all: Vec<String> = first.into_iter().chain(ops.iter().cloned()).collect();
    let by = usize::from(held);
    let changes: Vec<(usize, &[Step])> = changes.iter().map(|(at, s)| (at + by, *s)).collect();
    w.elsewhere(&all, &changes).await.split_off(by)
}

/// A shared value that is not in the call's copy is judged again at every read of it.
#[tokio::test]
async fn a_shared_value_of_an_object_closed_between_two_reads_is_not_answered() {
    const CLOSE_AND_STORE: &[Step] =
        &[Step::Shared(Some(STORED)), Step::Create { editor: "alice", member: false }, CLOSED_OWN];
    const CLOSE: &[Step] = &[Step::Shared(Some(STORED)), CLOSED_OWN];
    let mut wrong = Vec::new();
    for b in backends() {
        for (name, absent, during, want) in [
            ("absent, stored closed", true, CLOSE_AND_STORE, NONE),
            ("control: absent, nothing stored", true, &[][..], VALUE),
            ("closed by its own policy", false, CLOSE, NONE),
            ("control: nothing changed", false, &[], VALUE),
        ] {
            let w = World::new(b.store.clone(), ANCHOR[0], true).await;
            let w = declared(w, Kept::Shared, PUBLIC).await;
            if absent {
                w.apply(&[Step::Delete]).await;
            }
            let read = Via::Held.read(&w);
            let out = run_via(&w, Via::Held, &[read.clone(), read], &[(1, during)]).await;
            if out != [VALUE, want] {
                wrong.push(format!("[{}] held {name}", b.name));
            }
        }
        const STORE_CLOSED: &[Step] =
            &[Step::Create { editor: "alice", member: false }, CLOSED_OWN, Step::OtherShared(Some(STORED))];
        const REPLACE_CLOSED: &[Step] = &[CLOSED_OWN, Step::OtherShared(Some(STORED))];
        for (name, absent, before, during, want) in [
            ("absent, stored closed between two gets", true, false, STORE_CLOSED, NONE),
            ("control: absent, nothing stored", true, false, &[][..], VALUE),
            ("own policy, closed before the first get", false, true, REPLACE_CLOSED, NONE),
            ("control: own policy, nothing changed", false, true, &[], VALUE),
        ] {
            let w = foreign_world(b.store.clone(), PUBLIC, false).await;
            if absent {
                w.apply(&[Step::Delete]).await;
            } else {
                w.apply(&[OPEN_OWN]).await;
            }
            let read = get(MEMBER);
            let ok = match before {
                // One `get`, with the change before it.
                true => run_via(&w, Via::Get, &[read], &[(0, during)]).await == [want],
                false => run_via(&w, Via::Get, &[read.clone(), read], &[(1, during)]).await == [VALUE, want],
            };
            if !ok {
                wrong.push(format!("[{}] bound {name}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The reader named by a property of the object is the one stored when the shared value is read.
#[tokio::test]
async fn a_shared_value_follows_the_named_reader_stored_at_each_read() {
    let mut wrong = Vec::new();
    for b in backends() {
        for (name, own, via) in [
            ("another definition's, bound", false, Via::Get),
            ("another definition's, held", false, Via::Held),
            ("own definition's, held", true, Via::Held),
        ] {
            let renew = if own { Step::Shared(Some(STORED)) } else { Step::OtherShared(Some(STORED)) };
            let to_alice = [Step::Set("editor", "alice"), renew];
            let to_bob = [Step::Set("editor", "bob"), renew];
            let unchanged = [Step::Set("x", "2"), renew];
            for (row, editor, during, want) in [
                ("bob no longer the editor", "bob", &to_alice, [VALUE, NONE]),
                ("bob becomes the editor", "alice", &to_bob, [NONE, STORED]),
                ("control: bob stays the editor", "bob", &unchanged, [VALUE, STORED]),
                ("control: alice stays the editor", "alice", &unchanged, [NONE, NONE]),
            ] {
                let w = match own {
                    true => {
                        let w = World::new(b.store.clone(), ANCHOR[0], true).await;
                        declared(w, Kept::Shared, NAMED).await
                    }
                    false => foreign_world(b.store.clone(), NAMED, via == Via::Held).await,
                };
                w.apply(&[Step::Set("editor", editor)]).await;
                let read = via.read(&w);
                if run_via(&w, via, &[read.clone(), read], &[(1, during)]).await != want {
                    wrong.push(format!("[{}] {name}: {row}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A change to make between the read of a row and the read of the shared value: the hook waits for it at most
/// [`PAUSE`], so a writer that the read keeps out finishes after it.
struct Seam {
    reached: Receiver<()>,
    done: Sender<()>,
}

impl Seam {
    fn arm(path: &str, name: &str) -> Seam {
        let (reached_tx, reached) = channel();
        let (done, done_rx) = channel::<()>();
        let hook = Box::new(move || {
            let _ = reached_tx.send(());
            let _ = done_rx.recv_timeout(PAUSE);
        });
        hooks::once_at(Point::BetweenRowAndShared, path, name, hook);
        Seam { reached, done }
    }

    /// Makes `change` once the read is at the seam, if it gets there before the call ends.
    async fn meanwhile(&self, w: &World, change: &[Step], call: &Call) -> bool {
        let limit = Instant::now() + Duration::from_secs(60);
        loop {
            let ended = call.is_finished();
            if self.reached.try_recv().is_ok() {
                w.apply(change).await;
                let _ = self.done.send(());
                return true;
            }
            if ended {
                return false;
            }
            assert!(Instant::now() < limit, "the call neither reached the seam nor ended");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

/// A call of bob's on the object (`Via::Get`) or on the folder's `home`, held on the gate while `before` is made,
/// with `change` made between the row read and the shared read. The last answer, and whether the seam was reached.
async fn across(w: &World, via: Via, before: &[Step], change: &[Step]) -> (Option<String>, bool) {
    let home = format!("{}/home", w.fx.root);
    put(&w.fx, &home, json!({"x":"1"})).await;
    let mut input = Vec::new();
    if via == Via::Held {
        input.push(format!("setat {} note n", w.o));
    }
    input.push(w.fx.hold());
    input.push(via.read(w));
    let bound = if via == Via::Get { w.o.clone() } else { home };
    let pattern = format!("{}/{{id}}", w.folder);
    let seam = Seam::arm(&w.o, MEMBER);
    let begin = || start(&w.fx, &pattern, &bound, "bob", &input);
    let (call, ()) = at_gate(&w.fx, &w.fx.gate(), begin, || w.apply(before)).await;
    let fired = seam.meanwhile(w, change, &call).await;
    let (_ended, out) = call.end();
    (out.last().cloned(), fired)
}

/// Neither way round between the two reads answers the value written while the object was closed. A store that reads
/// both in one statement never reaches the seam.
#[tokio::test]
async fn no_value_written_while_the_object_was_closed_is_answered() {
    let mut wrong = Vec::new();
    for b in backends() {
        for via in VIAS {
            // Open, then closed by its own policy and given a new value between the two reads.
            let w = foreign_world(b.store.clone(), PUBLIC, via == Via::Held).await;
            w.apply(&[OPEN_OWN]).await;
            let close = [CLOSED_OWN, Step::OtherShared(Some(STORED))];
            let (answer, fired) = across(&w, via, &[], &close).await;
            if answer.as_deref() != Some(VALUE) && answer.as_deref() != Some(NONE) {
                wrong.push(format!("[{}] {via:?} closed between the two reads", b.name));
            }
            assert!(fired || b.name == "postgres", "[{}] {via:?}: the seam was not reached", b.name);

            // Closed with a new value, then given a clean one and opened between the two reads.
            let w = foreign_world(b.store.clone(), PUBLIC, via == Via::Held).await;
            w.apply(&[OPEN_OWN]).await;
            let open = [Step::OtherShared(Some(OTHER)), OPEN_OWN];
            let (answer, _) = across(&w, via, &close, &open).await;
            if answer.is_none() || answer.as_deref() == Some(STORED) {
                wrong.push(format!("[{}] {via:?} opened between the two reads", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// As above between the two reads a call loads its copy by: the verb's own shared value, and an object with its own
/// policy without `inherited`.
#[tokio::test]
async fn a_call_loads_no_value_written_while_the_object_was_closed() {
    let mut wrong = Vec::new();
    for b in backends() {
        let close = [CLOSED_OWN, Step::Shared(Some(STORED))];
        let open = [Step::Shared(Some(OTHER)), OPEN_OWN];
        for (name, before, change) in
            [("closed between the reads", &[][..], &close), ("opened between the reads", &close[..], &open)]
        {
            let w = World::new(b.store.clone(), ANCHOR[0], false).await;
            let w = declared(w, Kept::Shared, PUBLIC).await;
            w.apply(&[OPEN_OWN]).await;
            w.apply(before).await;
            let seam = Seam::arm(&w.o, "");
            let pattern = format!("{}/{{id}}", w.folder);
            let call = start(&w.fx, &pattern, &w.o, "bob", &[get(MEMBER)]);
            let fired = seam.meanwhile(&w, change, &call).await;
            let (_ended, out) = call.end();
            assert!(fired || b.name == "postgres", "[{}] {name}: the seam was not reached", b.name);
            if out.len() != 1 || out[0] == STORED {
                wrong.push(format!("[{}] {name}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// On PostgreSQL the row and the shared value are one request. A folder's rule, where one is asked, is another.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_reads_a_shared_value_and_its_row_in_one_request() {
    let mut wrong = Vec::new();
    for b in backends().into_iter().filter(|b| b.name == "postgres") {
        for (via, own_policy) in VIAS.into_iter().flat_map(|via| [(via, false), (via, true)]) {
            let w = foreign_world(b.store.clone(), PUBLIC, via == Via::Held).await;
            if own_policy {
                let policy = json!({"read":["public"],"write":["public"],"delete":["owner"]});
                put(&w.fx, &w.o, json!({"$policy":policy})).await;
            }
            let home = format!("{}/home", w.fx.root);
            put(&w.fx, &home, json!({"x":"1"})).await;
            let route = format!("{}/{{id}}:trips", w.folder);
            let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
            spec.granted_data = true;
            let (o, held) = (w.o.clone(), via == Via::Held);
            w.fx.exec.register_native_verb(
                &route,
                spec,
                Arc::new(move |ctx: &mut NativeCtx| {
                    if held {
                        ctx.set_at(&o, "note", "n")?;
                    }
                    let mut made = Vec::new();
                    for _ in 0..3 {
                        let before = crate::pg::read_trips();
                        let found = match via {
                            Via::Get => ctx.get(MEMBER)?,
                            _ => ctx.get_at(&o, MEMBER)?,
                        };
                        let trips = crate::pg::read_trips() - before;
                        made.push(format!("{trips} {}", found.as_deref() == Some(VALUE)));
                    }
                    Ok(made.join(",").into_bytes())
                }),
            );
            let bound = if via == Via::Get { &w.o } else { &home };
            let out =
                w.fx.exec
                    .invoke(&format!("{bound}:trips"), Some(VerbKind::Action), &principal("bob"), Vec::new())
                    .unwrap_or_else(|e| panic!("invoke: {e:?}"));
            let out = String::from_utf8_lossy(&out).to_string();
            let want = if own_policy { "1 true,1 true,1 true" } else { "2 true,2 true,2 true" };
            if out != want {
                wrong.push(format!("{via:?}, own policy {own_policy}: trips per get {out}"));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong counts: {wrong:#?}");
}

/// The call's own write of one shared name is no change by another to the rest.
#[tokio::test]
async fn a_shared_write_of_the_call_leaves_two_equal_gets_equal() {
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        // Where the folder hands down reading alone, the object's own policy lets bob write.
        let ways = ANCHOR.iter().map(|&w| (w, false)).chain(WAYS.iter().map(|&w| (w, true)));
        for (way, own_policy) in ways {
            for second in ["set tag v", "remove tag"] {
                let mut w = World::new(b.store.clone(), way, false).await;
                if own_policy {
                    w = taking_in(w).await;
                }
                let w = declared(w, Kept::Shared, NAMED).await;
                let mut props = kept_props("shared", NAMED, PUBLIC);
                props.iter_mut().filter(|p| p.name == "tag").for_each(|p| p.acl.write = vec!["public".to_string()]);
                set_props(&w.fx, &format!("{}/{{id}}:keep", w.fx.root), props);
                let ops = ["set editor bob", second, &get_member, &get_member];
                let out = w.kept_ops(Kept::Shared, &ops, &[]).await;
                if out != ["ok", "ok", VALUE, VALUE] {
                    wrong.push(format!("[{}] {way:?} own={own_policy} {second}: {out:?}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A held parent that the call deleted hands nothing down, also where its own rule keeps the name `shared`.
#[tokio::test]
async fn a_deleted_held_parent_with_a_shared_rule_of_its_own_hands_nothing_down() {
    let mut wrong = Vec::new();
    for b in backends() {
        for shared_at_parent in [true, false] {
            for changed in [true, false] {
                let fx = Fx::new(b.store.clone(), Cfg { atomic: true, folder_rules: true, ..Cfg::default() }).await;
                let (home, ws) = (format!("{}/home", fx.root), format!("{}/ws", fx.root));
                let child = format!("{ws}/o");
                let everyone = json!({"read":["public"],"write":["owner","sub:bob"],"delete":["owner","sub:bob"]});
                let ws_body = json!({"x":"1", MEMBER: VALUE, "$policy": everyone});
                put(&fx, &home, json!({"x":"1","$policy": everyone})).await;
                put(&fx, &ws, ws_body).await;
                put(&fx, &child, json!({"x":"1","$policy": everyone})).await;
                // Both rules are anchored at the root, so the parent may still be deleted.
                declare(&fx, &format!("{}/{{id}}/{{id}}:keep", fx.root), "instance", true, PUBLIC, OWNER);
                if shared_at_parent {
                    declare(&fx, &format!("{}/{{id}}:keep", fx.root), "shared", false, PUBLIC, OWNER);
                }
                let input = vec![format!("deleteat {ws}"), fx.hold(), format!("getat {child} {MEMBER}")];
                let pattern = format!("{}/{{id}}", fx.root);
                let begin = || start(&fx, &pattern, &home, "bob", &input);
                let (call, ()) = at_gate(&fx, &fx.gate(), begin, || async {
                    if changed {
                        let mut record = fx.st.store.get_attrs(&ws).expect("read");
                        record.insert(MEMBER.to_string(), Value::from(STORED));
                        fx.st.store.put_attrs(&ws, &record).expect("write");
                    }
                })
                .await;
                let (_ended, out) = call.end();
                assert!(out.len() == 3 && out[0] == "ok", "[{}] the call ran: {:?}", b.name, out.first());
                if out[2] != NONE {
                    wrong.push(format!("[{}] shared_at_parent={shared_at_parent} changed={changed}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// Which property the matrices read, both with their readers named by another property.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Member {
    Ordinary,
    /// `shared` state of another definition.
    Foreign,
}

const MEMBERS: [Member; 2] = [Member::Ordinary, Member::Foreign];
const GETS: [Via; 2] = [Via::Get, Via::Held];

impl Member {
    /// A change of the value read, where the value is read from the store whatever the call copied.
    fn replaced(self) -> Option<Step> {
        (self == Member::Foreign).then_some(Step::OtherShared(Some(STORED)))
    }
}

struct Named<'a> {
    reads: &'a [&'a str],
    editor_writers: &'a [&'a str],
    editor_final: bool,
    keeper_writers: &'a [&'a str],
    /// What alice stores.
    stored: Value,
}

impl Default for Named<'_> {
    fn default() -> Self {
        Named {
            reads: NAMED,
            editor_writers: PUBLIC,
            editor_final: false,
            keeper_writers: PUBLIC,
            stored: json!({ "editor": "alice" }),
        }
    }
}

/// The folder open, `member` holding its value, and the names its rules read.
async fn named(store: Arc<dyn Store>, member: Member, via: Via, n: Named<'_>) -> World {
    let w = World::new(store, ANCHOR[0], via == Via::Held).await;
    put(&w.fx, &w.o, json!({ MEMBER: null })).await;
    let keep = format!("{}/{{id}}:keep", w.folder);
    deploy_declarer(&w.fx, &keep);
    let mut editor = prop("editor", "instance", PUBLIC, n.editor_writers);
    editor.final_ = n.editor_final;
    let mut props =
        vec![editor, prop("keeper", "instance", PUBLIC, n.keeper_writers), prop("lock", "instance", PUBLIC, PUBLIC)];
    match member {
        Member::Ordinary => props.push(prop(MEMBER, "instance", n.reads, OWNER)),
        Member::Foreign => another_definitions(&w, n.reads),
    }
    set_props(&w.fx, &keep, props);
    // Stored directly: some of the write rules under test would refuse alice too.
    rewrite(&w.fx, &w.o, |r| r.extend(n.stored.as_object().expect("members").clone()));
    if member == Member::Ordinary {
        let wrote = w.fx.run("alice", "run", &format!("set {MEMBER} {VALUE}"));
        assert!(wrote == ["ok"], "setup: the member's value");
    }
    w.apply(&[Step::Open]).await;
    w
}

/// A write as `via` makes it.
fn write(w: &World, via: Via, op: &str, name: &str, value: &str) -> String {
    match (via, op) {
        (Via::Held, _) => format!("{op}at {} {name} {value}", w.o).trim_end().to_string(),
        _ => format!("{op} {name} {value}").trim_end().to_string(),
    }
}

/// The call names itself the reader and then reads: the value as stored now, whatever another changed beside.
#[tokio::test]
async fn a_value_read_from_the_store_is_judged_with_the_calls_own_write() {
    let mut wrong = Vec::new();
    for b in backends() {
        for member in MEMBERS {
            for via in GETS {
                let other = vec![Step::Set("x", "2")];
                let renewed: Vec<Step> = other.iter().copied().chain(member.replaced()).collect();
                for (name, during, want) in
                    [("nothing else", &[][..], VALUE), ("another property changed", &other, VALUE)].into_iter().chain(
                        member.replaced().map(|_| ("another property and the value changed", &renewed[..], STORED)),
                    )
                {
                    let w = named(b.store.clone(), member, via, Named::default()).await;
                    let ops = [write(&w, via, "set", "editor", "bob"), via.read(&w)];
                    let out = run_via(&w, via, &ops, &[(1, during)]).await;
                    assert!(out[0] == "ok", "[{}] {member:?} {via:?} {name}: setup", b.name);
                    if out[1] != want {
                        wrong.push(format!("[{}] {member:?} {via:?} {name}", b.name));
                    }
                    let w = named(b.store.clone(), member, via, Named::default()).await;
                    if run_via(&w, via, &[via.read(&w)], &[(0, during)]).await != [NONE] {
                        wrong.push(format!("[{}] {member:?} {via:?} {name}: control without the write", b.name));
                    }
                }
            }
            // `get-at` of the bound path of a name the call did not write reads the stored object (ADR-0080).
            let w = named(b.store.clone(), member, Via::Get, Named::default()).await;
            let ops = ["set editor bob".to_string(), Via::GetAt.read(&w)];
            if w.on_object("bob", &ops, &[]).await != ["ok", NONE] {
                wrong.push(format!("[{}] {member:?}: get-at of the bound path", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A write the stored object no longer takes from the caller names nobody, and neither does a refused one.
#[tokio::test]
async fn a_write_the_stored_object_no_longer_takes_gives_no_read() {
    const OTHER_CHANGE: Step = Step::Set("x", "2");
    let mut wrong = Vec::new();
    for b in backends() {
        for member in MEMBERS {
            for via in GETS {
                for (name, shape, during) in [
                    (
                        "the object's policy",
                        Named::default as fn() -> Named<'static>,
                        vec![Step::OwnPolicy { read: PUBLIC, writers: OWNER }, OTHER_CHANGE],
                    ),
                    ("the folder's policy", Named::default, vec![Step::OpenToRead, OTHER_CHANGE]),
                    (
                        "the writer named by the write rule",
                        || Named {
                            editor_writers: &["prop:keeper"],
                            stored: json!({"editor":"alice","keeper":"bob"}),
                            ..Named::default()
                        },
                        vec![Step::Set("keeper", "alice")],
                    ),
                    (
                        "a final property written since",
                        || Named { editor_final: true, stored: json!({"note":"n"}), ..Named::default() },
                        vec![Step::Set("editor", "alice")],
                    ),
                ] {
                    for (row, during, want) in
                        [("refused", during.clone(), NONE), ("control: still taken", vec![OTHER_CHANGE], VALUE)]
                    {
                        let w = named(b.store.clone(), member, via, shape()).await;
                        let ops = [write(&w, via, "set", "editor", "bob"), via.read(&w), via.read(&w)];
                        let out = run_via(&w, via, &ops, &[(2, &during)]).await;
                        let case = format!("[{}] {member:?} {via:?} {name}, {row}", b.name);
                        assert!(out[0] == "ok", "{case}: setup: {}", out[0]);
                        if out[1..] != [VALUE, want] {
                            wrong.push(case);
                        }
                    }
                }
                // `keeper` as the call wrote it names no writer of `editor`: that write is refused, so it names nobody.
                let shape = Named {
                    editor_writers: &["prop:keeper"],
                    keeper_writers: &["prop:lock"],
                    stored: json!({"editor":"alice","keeper":"alice","lock":"bob"}),
                    ..Named::default()
                };
                let w = named(b.store.clone(), member, via, shape).await;
                let mut ops = vec![write(&w, via, "set", "keeper", "bob"), write(&w, via, "set", "editor", "bob")];
                ops.extend([via.read(&w), via.read(&w)]);
                let out = run_via(&w, via, &ops, &[]).await;
                let case = format!("[{}] {member:?} {via:?} a write that stood on another", b.name);
                assert!(out[..2] == ["ok", "ERR:forbidden"], "{case}: setup: {:?}", &out[..2]);
                if out[2..] != [NONE, NONE] {
                    wrong.push(case);
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The call's own removal of the name its rule reads admits nobody, while the stored object takes the removal.
#[tokio::test]
async fn a_removal_of_the_call_counts_while_the_stored_object_takes_it() {
    const OTHER_CHANGE: Step = Step::Set("x", "2");
    let mut wrong = Vec::new();
    for b in backends() {
        for member in MEMBERS {
            for via in GETS {
                for (name, during, want) in [
                    ("removal taken", &[OTHER_CHANGE][..], NONE),
                    ("removal no longer taken", &[Step::OpenToRead, OTHER_CHANGE], VALUE),
                ]
                .into_iter()
                .chain((member == Member::Foreign).then_some((
                    "removal no longer taken, the object unchanged",
                    &[Step::OpenToRead][..],
                    VALUE,
                ))) {
                    let shape = Named { stored: json!({"editor":"bob"}), ..Named::default() };
                    let w = named(b.store.clone(), member, via, shape).await;
                    let ops = [write(&w, via, "remove", "editor", ""), via.read(&w), via.read(&w)];
                    let out = run_via(&w, via, &ops, &[(2, during)]).await;
                    let case = format!("[{}] {member:?} {via:?} {name}", b.name);
                    assert!(out[0] == "ok", "{case}: setup: {}", out[0]);
                    if out[1..] != [NONE, want] {
                        wrong.push(case);
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// While nothing is stored at the path the creator's view decides, with what the call wrote; once something is
/// stored, that does, with the writes of the call that the stored object takes.
#[tokio::test]
async fn a_shared_value_of_an_object_the_call_creates_is_read_as_its_creator_until_it_is_stored() {
    const CREATE: Step = Step::Create { editor: "alice", member: false };
    let mut wrong = Vec::new();
    for b in backends() {
        for via in GETS {
            // The call writes the ordinary property itself, so it reads its own value back. `owner` of a `shared`
            // property is the owner of the verb that declares it, not the creator.
            for (member, reads, during, want) in [
                (Member::Ordinary, OWNER, &[][..], VALUE),
                (Member::Ordinary, OWNER, &[CREATE], VALUE),
                (Member::Foreign, OWNER, &[], NONE),
                (Member::Foreign, PUBLIC, &[], VALUE),
            ] {
                let out: Vec<String> = match member {
                    Member::Ordinary => {
                        let shape = Named { reads, stored: json!({"note":"n"}), ..Named::default() };
                        let w = named(b.store.clone(), member, via, shape).await;
                        w.apply(&[Step::Delete]).await;
                        let ops = [write(&w, via, "set", MEMBER, VALUE), via.read(&w)];
                        run_via(&w, via, &ops, &[(1, during)]).await
                    }
                    Member::Foreign => {
                        let w = foreign_world(b.store.clone(), reads, via == Via::Held).await;
                        w.apply(&[Step::Delete]).await;
                        // `run_via` makes the write that creates the object for `Via::Held` itself.
                        match via {
                            Via::Held => {
                                let out = run_via(&w, via, &[via.read(&w)], &[(0, during)]).await;
                                ["ok".to_string()].into_iter().chain(out).collect()
                            }
                            _ => run_via(&w, via, &["set note n".to_string(), via.read(&w)], &[(1, during)]).await,
                        }
                    }
                };
                if out != ["ok", want] {
                    wrong.push(format!("[{}] {member:?} {via:?} {reads:?} {during:?}: {out:?}", b.name));
                }
            }
            // The folder's own `owner` is the folder's, which the creator is not.
            let w = foreign_world(b.store.clone(), PUBLIC, via == Via::Held).await;
            w.apply(&[Step::Delete, Step::Close]).await;
            let out = match via {
                Via::Held => run_via(&w, via, &[via.read(&w)], &[]).await,
                _ => run_via(&w, via, &["set note n".to_string(), via.read(&w)], &[]).await.split_off(1),
            };
            if out != [NONE] {
                wrong.push(format!("[{}] {via:?} folder open to its owner alone: {out:?}", b.name));
            }
        }
        for via in GETS {
            for (name, editor_writers, during, want) in [
                ("nothing stored", PUBLIC, &[][..], VALUE),
                ("stored by another, the write taken", PUBLIC, &[CREATE], VALUE),
                ("stored by another, the write refused", OWNER, &[CREATE], NONE),
            ] {
                let shape = Named { editor_writers, stored: json!({"note":"n"}), ..Named::default() };
                let w = named(b.store.clone(), Member::Foreign, via, shape).await;
                w.apply(&[Step::Delete]).await;
                let ops = [write(&w, via, "set", "editor", "bob"), via.read(&w)];
                let out = run_via(&w, via, &ops, &[(1, during)]).await;
                if out != ["ok", want] {
                    wrong.push(format!("[{}] {via:?} prop:editor, {name}: {out:?}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A refused read settles nothing: once the object admits the caller, the value is the one stored now.
#[tokio::test]
async fn a_refused_read_keeps_no_value() {
    let get_member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for kept in KEPT {
            let (erase, replace) = match kept {
                Kept::Shared => (Step::Shared(None), Step::Shared(Some(STORED))),
                _ => (Step::Erase(MEMBER), Step::Set(MEMBER, STORED)),
            };
            for (name, change, want) in [
                ("erased", Some(erase), NONE),
                ("replaced", Some(replace), STORED),
                ("control: as it was", None, VALUE),
            ] {
                // The folder above is opened.
                let w = World::new(b.store.clone(), ANCHOR[0], kept == Kept::Held).await;
                let w = declared(w, kept, PUBLIC).await;
                w.apply(&[Step::Close]).await;
                let during: Vec<Step> = change.into_iter().chain([Step::Open]).collect();
                let ops = ["set note n", &get_member, &get_member];
                let out = w.kept_ops(kept, &ops, &[(2, &during)]).await;
                let case = format!("[{}] {kept:?} {name}", b.name);
                assert!(out[0] == "ok", "{case}: setup");
                if out[1..] != [NONE, want] {
                    wrong.push(format!("{case}: opened above"));
                }

                // The object's own policy names its reader, which the call writes.
                let w = World::new(b.store.clone(), ANCHOR[0], kept == Kept::Held).await;
                let w = declared(w, kept, PUBLIC).await;
                let policy = json!({"read":["owner","prop:lead"],"write":BOB,"delete":["owner"]});
                put(&w.fx, &w.o, json!({"lead":"alice","$policy":policy})).await;
                let during: Vec<Step> = change.into_iter().collect();
                let ops = ["set note n", &get_member, "set lead bob", &get_member];
                let out = w.kept_ops(kept, &ops, &[(2, &during)]).await;
                assert!(out[0] == "ok" && out[2] == "ok", "{case}: setup: {out:?}");
                if out[1] != NONE || out[3] != want {
                    wrong.push(format!("{case}: the call named its reader"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// As the first matrix, where the object's own `$policy` names the reader.
#[tokio::test]
async fn an_object_policy_that_names_a_written_reader_admits_it_while_the_write_is_taken() {
    let mut wrong = Vec::new();
    for b in backends() {
        for member in MEMBERS {
            for via in GETS {
                let other = [Step::Set("x", "2")];
                let renewed: Vec<Step> = other.iter().copied().chain(member.replaced()).collect();
                let refused = [Step::LeadWriters(OWNER), Step::Set("x", "2")];
                let mut rows = vec![
                    ("nothing else", true, &[][..], VALUE),
                    ("another property changed", true, &other[..], VALUE),
                    ("the write no longer taken", true, &refused[..], NONE),
                    ("the stored reader is now a list", true, &[Step::LeadList], NONE),
                    ("control: without the write", false, &other[..], NONE),
                ];
                if member.replaced().is_some() {
                    rows.push(("another property and the value changed", true, &renewed[..], STORED));
                }
                for (name, writes, during, want) in rows {
                    let shape = Named { reads: PUBLIC, stored: json!({"note":"n"}), ..Named::default() };
                    let w = named(b.store.clone(), member, via, shape).await;
                    let declarer = format!("{}/{{id}}:lead", w.folder);
                    deploy_declarer(&w.fx, &declarer);
                    w.apply(&[Step::LeadWriters(PUBLIC)]).await;
                    let policy = json!({"read":["owner","prop:lead"],"write":BOB,"delete":["owner"]});
                    put(&w.fx, &w.o, json!({"lead":"alice","$policy":policy})).await;
                    let mut ops = Vec::new();
                    if writes {
                        ops.push(write(&w, via, "set", "lead", "bob"));
                    }
                    let at = ops.len();
                    ops.push(via.read(&w));
                    let out = run_via(&w, via, &ops, &[(at, during)]).await;
                    let case = format!("[{}] {member:?} {via:?} {name}", b.name);
                    assert!(!writes || out[0] == "ok", "{case}: setup: {}", out[0]);
                    if out[at] != want {
                        wrong.push(case);
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A writer that holds the object delays a read of it only as long as the call may run. PostgreSQL reads without the
/// object's lock.
#[tokio::test]
async fn a_slow_writer_delays_a_shared_read_no_longer_than_the_call_may_run() {
    let mut wrong = Vec::new();
    for b in backends().into_iter().filter(|b| b.name != "postgres") {
        for (name, let_go, wall) in [("held past the wall", None, 2_000), ("let go in time", Some(500), 30_000)] {
            let w = foreign_world(b.store.clone(), PUBLIC, false).await;
            let home = format!("{}/home", w.fx.root);
            put(&w.fx, &home, json!({"x":"1"})).await;
            let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
            spec.granted_data = true;
            spec.limits.wall_clock_ms = wall;
            let o = w.o.clone();
            w.fx.exec.register_native_verb(
                &format!("{}/{{id}}:brief", w.folder),
                spec,
                Arc::new(move |ctx: &mut NativeCtx| {
                    let found = ctx.get_at(&o, MEMBER)?;
                    Ok(found.unwrap_or_else(|| NONE.to_string()).into_bytes())
                }),
            );
            let park = w.fx.fault.park_next_put_attrs(&w.o);
            let (exec, stored) = (w.fx.exec.clone(), format!("{}:run", w.o));
            let writer = std::thread::spawn(move || {
                exec.invoke(&stored, Some(VerbKind::Action), &principal("alice"), b"set note n".to_vec()).map(|_| ())
            });
            assert!(park.wait_reached(Duration::from_secs(60)), "[{}] the writer was not held", b.name);
            let (tx, rx) = channel();
            let (exec, read) = (w.fx.exec.clone(), format!("{home}:brief"));
            let began = Instant::now();
            std::thread::spawn(move || {
                let out = exec.invoke(&read, Some(VerbKind::Action), &principal("bob"), Vec::new());
                let out = out.map(|o| String::from_utf8_lossy(&o).to_string()).map_err(|e| format!("{e:?}"));
                let _ = tx.send(out);
            });
            let out = match let_go {
                Some(after) => {
                    std::thread::sleep(Duration::from_millis(after));
                    park.release();
                    rx.recv_timeout(Duration::from_secs(15))
                }
                None => rx.recv_timeout(Duration::from_secs(15)),
            };
            let took = began.elapsed();
            park.release();
            writer.join().expect("writer").unwrap_or_else(|e| panic!("the write: {e:?}"));
            let good = match (&out, let_go) {
                (Ok(Ok(v)), Some(_)) => v == VALUE,
                (Ok(Err(e)), None) => e.to_lowercase().contains("timeout") && took >= Duration::from_secs(2),
                _ => false,
            };
            if !good {
                let kind = match &out {
                    Ok(Ok(_)) => "answered",
                    Ok(Err(_)) => "failed",
                    Err(_) => "did not end",
                };
                wrong.push(format!("[{}] {name}: {kind} after {took:?}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The member declared `shared` at the literal path `path` of an isolating or in-process host, with its value.
async fn declared_at(fx: &guest::Fx, path: &str) {
    let q = format!("modules?verb={path}:keep2&kind=action&exec=public&lang=text/javascript");
    let source = br#"function invoke(i){ return "ok"; }"#.to_vec();
    let r = fx.call("POST", &q, Some(&fx.alice), Some("text/javascript"), source).await;
    assert_eq!(r.status, axum::http::StatusCode::CREATED, "deploy the declaring verb: {}", r.text);
    let props =
        json!({"dataProperties":[{"name":MEMBER,"scope":"shared","acl":{"read":["public"],"write":["owner"]}}]});
    let props = props.to_string().into_bytes();
    let at = format!("{path}:keep2/props");
    let r = fx.call("PUT", &at, Some(&fx.alice), Some("application/json"), props).await;
    assert_eq!(r.status, axum::http::StatusCode::NO_CONTENT, "declare the member: {}", r.text);
    fx.store.put_attrs(&format!("@shared/{path}"), &shared_value(VALUE)).expect("write");
}

/// Each backend in process and the isolated worker, with and without `atomic-invocation`.
async fn guest_lanes() -> Vec<(String, guest::Fx)> {
    let (Some(probe), Some(runner)) = (guest::have_probe(), guest::have_runner()) else { return Vec::new() };
    let mut out = Vec::new();
    for atomic in [false, true] {
        let cfg = guest::Cfg { atomic, ..guest::Cfg::default() };
        out.extend(guest::lanes(&probe, &runner, false, cfg).await);
        // A worker inherits the database URL and would open the database in place of the fixture's store.
        if std::env::var_os("RESTACT_DATABASE_URL").is_none() {
            out.extend(guest::lanes(&probe, &runner, true, cfg).await);
        }
    }
    out
}

/// Runs a verb and requires it to end with the shared value in its answer.
async fn answers_in_time(fx: &guest::Fx, case: &str, verb: &str, path: &str, ops: &str, wrong: &mut Vec<String>) {
    match tokio::time::timeout(LIMIT, fx.run_raw(Some(&fx.bob), verb, path, ops)).await {
        Err(_) => wrong.push(format!("{case}: did not end")),
        Ok(r) if !r.status.is_success() || !r.text.contains(VALUE) => {
            wrong.push(format!("{case}: {}", r.status));
        }
        Ok(_) => {}
    }
}

/// A call that has written an object, or is writing it, reads a shared value of it and ends: it never waits for
/// itself. No guest code runs inside a compare-and-swap, which commits before anything else hears of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_never_waits_for_itself_to_read_a_shared_value() {
    let mut wrong = Vec::new();
    for (name, fx) in guest_lanes().await {
        let atomic = name.ends_with("atomic=true");
        let open = json!({"read":["public"],"write":["public"],"delete":["owner"]}).to_string();
        let (o, p) = (fx.p("o"), fx.p("p"));
        for path in [&o, &p] {
            fx.seed(path, &open, json!({"x":"1"})).await;
            declared_at(&fx, path).await;
        }
        // Between compare-and-swaps on the same object, which `atomic-invocation` does not have.
        if !atomic {
            let ops = format!("cas {o} k 1 -\ngetat {o} {MEMBER}\ncas {o} k 2 j:1\ngetat {o} {MEMBER}\ncas {o} j 1 -");
            answers_in_time(&fx, &format!("[{name}] around set-at-if"), "run", &p, &ops, &mut wrong).await;
        }
        // Held, read and then committed.
        let ops = format!("setat {o} n 1\ngetat {o} {MEMBER}");
        answers_in_time(&fx, &format!("[{name}] held, then committed"), "run", &p, &ops, &mut wrong).await;
        // A composed verb reads what its caller wrote and has not committed.
        for read in [format!("getat {o} {MEMBER}"), format!("get {MEMBER}")] {
            let ops = format!("set note n\ncall {o}:run {read}");
            let case = format!("[{name}] composed {}", read.split(' ').next().unwrap_or_default());
            answers_in_time(&fx, &case, "ownerc", &o, &ops, &mut wrong).await;
        }
        // Two calls that write and read the same two objects in opposite order.
        for round in 0..10 {
            let one = format!("setat {o} n 1\nsetat {p} n 1\ngetat {o} {MEMBER}\ngetat {p} {MEMBER}");
            let two = format!("setat {p} n 2\nsetat {o} n 2\ngetat {p} {MEMBER}\ngetat {o} {MEMBER}");
            let (home, away) = (fx.p("h1"), fx.p("h2"));
            let calls = async {
                tokio::join!(
                    fx.run_raw(Some(&fx.bob), "run", &home, &one),
                    fx.run_raw(Some(&fx.bob), "run", &away, &two)
                )
            };
            match tokio::time::timeout(LIMIT, calls).await {
                Ok((a, b)) if a.status.is_success() && b.status.is_success() => {}
                Ok((a, b)) => wrong.push(format!("[{name}] opposite order {round}: {} {}", a.status, b.status)),
                Err(_) => wrong.push(format!("[{name}] opposite order {round}: did not end")),
            }
            if !wrong.is_empty() {
                break;
            }
        }
    }
    assert!(wrong.is_empty(), "wrong: {wrong:#?}");
}

/// Accessors and a lifecycle hook that read a shared value of the object being written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn accessors_and_hooks_read_a_shared_value_of_the_object_being_written() {
    let mut wrong = Vec::new();
    for (name, fx) in guest_lanes().await {
        let open = json!({"read":["public"],"write":["public"],"delete":["owner"]}).to_string();
        let o = fx.p("o");
        let seen = format!("{}seen/it", fx.root);
        fx.seed(&o, &open, json!({"x":"1"})).await;
        fx.seed(&seen, &open, json!({"x":"1"})).await;
        declared_at(&fx, &o).await;
        let read = format!(r#"String(obj.get("{MEMBER}"))+String(obj.getAt("{o}","{MEMBER}"))"#);
        for (verb, kind, source) in [
            ("get", "function", format!("function invoke(i){{ return {read}; }}")),
            ("set", "action", format!(r#"function invoke(i){{ obj.set("n","1"); return {read}; }}"#)),
            ("update", "action", format!(r#"function invoke(i){{ obj.set("n","2"); return {read}; }}"#)),
            ("onChange", "action", format!(r#"function invoke(i){{ obj.setAt("{seen}","v",{read}); return "ran"; }}"#)),
        ] {
            let q = format!("modules?verb={o}:{verb}&kind={kind}&exec=public&object=allow&lang=text/javascript");
            let r = fx.call("POST", &q, Some(&fx.alice), Some("text/javascript"), source.into_bytes()).await;
            assert_eq!(r.status, axum::http::StatusCode::CREATED, "[{name}] deploy :{verb}: {}", r.text);
        }
        for (method, body) in [("GET", ""), ("PATCH", "{}"), ("PUT", r#"{"x":"2"}"#)] {
            let ctype = (!body.is_empty()).then_some("application/json");
            let call = fx.call(method, &o, Some(&fx.alice), ctype, body.as_bytes().to_vec());
            match tokio::time::timeout(LIMIT, call).await {
                Err(_) => wrong.push(format!("[{name}] {method}: did not end")),
                Ok(r) if !r.status.is_success() => wrong.push(format!("[{name}] {method}: {}", r.status)),
                Ok(r) if method == "GET" && !r.text.contains(VALUE) => {
                    wrong.push(format!("[{name}] {method}: no value"));
                }
                Ok(_) => {}
            }
        }
        // A data-plane write of an object with no write accessor fires the hook.
        let q = format!("{o}:update/code");
        let _ = fx.call("DELETE", &q, Some(&fx.alice), None, Vec::new()).await;
        let put = fx.put_json(&o, r#"{"x":"3"}"#);
        if tokio::time::timeout(LIMIT, put).await.is_err() {
            wrong.push(format!("[{name}] a write with a hook: did not end"));
        }
        let limit = Instant::now() + LIMIT;
        while !fx.attrs(&seen).get("v").is_some_and(|v| v.to_string().contains(VALUE)) {
            if Instant::now() > limit {
                wrong.push(format!("[{name}] the hook did not read the value"));
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    assert!(wrong.is_empty(), "wrong: {wrong:#?}");
}

/// How many reads of the row at `path` the counted commands of one call made.
fn reads_of(reads: &[String], path: &str) -> usize {
    reads.iter().filter(|p| *p == path).count()
}

/// Every read of a shared value that is not in the copy reads the object's row and the shared record.
#[tokio::test]
async fn each_get_of_a_shared_value_reads_the_row_and_the_record() {
    let mut wrong = Vec::new();
    for b in backends() {
        for via in VIAS {
            let w = foreign_world(b.store.clone(), PUBLIC, via == Via::Held).await;
            let home = format!("{}/home", w.fx.root);
            put(&w.fx, &home, json!({"x":"1"})).await;
            let bound = if via == Via::Get { &w.o } else { &home };
            let first: Vec<String> = (via == Via::Held).then(|| format!("setat {} note n", w.o)).into_iter().collect();
            let made = |n: usize| {
                let ops = vec![via.read(&w); n];
                let (reads, _, out) = window_log(&w.fx, &format!("{bound}:run"), "bob", &first, &ops, || {});
                assert!(out.iter().all(|l| l == VALUE), "[{}] {via:?} x{n}: the reads answer", b.name);
                (reads_of(&reads, &w.o), reads_of(&reads, &format!("@shared/{}", w.o)))
            };
            let (one, ten) = (made(1), made(10));
            // PostgreSQL reads the two in one statement, which its own test counts.
            if b.name != "postgres" && (ten.0 - one.0, ten.1 - one.1) != (9, 9) {
                wrong.push(format!(
                    "[{}] {via:?}: nine more gets made {} and {}",
                    b.name,
                    ten.0 - one.0,
                    ten.1 - one.1
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong counts: {wrong:#?}");
}

/// A rule that names nothing the call wrote reads no more of the policies above after a write, and an object with a
/// policy of its own without `inherited` reads nothing above, whatever its rule names.
#[tokio::test]
async fn a_judged_write_reads_no_more_of_the_policies_above() {
    let mut wrong = Vec::new();
    for b in backends() {
        for own_policy in [false, true] {
            let w = World::new(b.store.clone(), ANCHOR[0], false).await;
            w.apply(&[Step::Open]).await;
            let policy = json!({"read":["owner","prop:lead"],"write":BOB,"delete":["owner"]});
            if own_policy {
                put(&w.fx, &w.o, json!({"lead":"bob","$policy":policy})).await;
            }
            let made = |write: &str, n: usize| {
                let ops = vec![get(MEMBER); n];
                let first = [write.to_string()];
                let (reads, _, _) = window_log(&w.fx, &format!("{}:run", w.o), "bob", &first, &ops, || {});
                reads_of(&reads, &w.folder)
            };
            let without = made("get x", 10) - made("get x", 1);
            for write in ["set note n", "set lead bob"] {
                let with = made(write, 10) - made(write, 1);
                let allowed = if own_policy { 0 } else { without };
                if (write == "set note n" || own_policy) && with > allowed {
                    wrong.push(format!("[{}] own_policy={own_policy} {write}: {with} more reads above", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong counts: {wrong:#?}");
}

/// An object whose own policy refuses the caller. Once the call wrote to it, each refused `get` may read the row again,
/// and at least the first one does. Before that none does.
#[tokio::test]
async fn a_refused_read_reads_the_row_only_of_a_written_object() {
    let mut wrong = Vec::new();
    for b in backends() {
        let w = World::new(b.store.clone(), ANCHOR[0], false).await;
        w.apply(&[Step::Open, Step::OwnPolicy { read: OWNER, writers: BOB }]).await;
        for (first, n) in [(&["set note n".to_string()][..], 1), (&["set note n".to_string()], 10), (&[], 1), (&[], 10)]
        {
            let ops = vec![get(MEMBER); n];
            let (reads, _, out) = window_log(&w.fx, &format!("{}:run", w.o), "bob", first, &ops, || {});
            assert!(out.iter().all(|l| l == NONE), "[{}] x{n}: refused", b.name);
            let made = reads_of(&reads, &w.o);
            let want = if first.is_empty() { 0..=0 } else { 1..=n };
            if !want.contains(&made) {
                wrong.push(format!("[{}] {} writes, x{n}: {made} reads of the row", b.name, first.len()));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong counts: {wrong:#?}");
}

/// Once the folder above admits the caller after a refusal, the row is read at most once however many gets follow.
#[tokio::test]
async fn an_admitted_read_after_a_refused_one_reads_no_further_row() {
    let mut wrong = Vec::new();
    for b in backends() {
        let w = World::new(b.store.clone(), ANCHOR[0], false).await;
        let folder_read_by = |read: &str| {
            let policy = above(ANCHOR[0].0, read).to_string();
            rewrite(&w.fx, &w.folder, |r| {
                r.insert("$policy".to_string(), Value::from(policy));
            });
        };
        let first = ["set note n".to_string(), get(MEMBER)];
        let made = |n: usize| {
            folder_read_by("owner");
            let ops = vec![get(MEMBER); n];
            let verb = format!("{}:run", w.o);
            let (reads, _, out) = window_log(&w.fx, &verb, "bob", &first, &ops, || folder_read_by("public"));
            assert!(out.iter().all(|l| l == VALUE), "[{}] x{n}: admitted", b.name);
            reads_of(&reads, &w.o)
        };
        let (one, ten) = (made(1), made(10));
        if one > 1 || ten != one {
            wrong.push(format!("[{}] {one} reads of the row for one get, {ten} for ten", b.name));
        }
    }
    assert!(wrong.is_empty(), "wrong counts: {wrong:#?}");
}

/// Reads the member, says on the flag object that it did, waits to be let go on and reads it again.
const TWICE: &str = r#"
function invoke(i) {
  function show(v) { return (v === null || v === undefined) ? "<none>" : String(v); }
  var before = show(obj.get("closed"));
  compose(i + ":run", "multi\nset started 1");
  while (String(obj.getAt(i, "go") || "") !== "1") {}
  return before + "|" + show(obj.get("closed"));
}
"#;

/// An isolated worker judges each read of another definition's shared value by the object as stored then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_isolated_worker_judges_each_read_of_a_shared_value() {
    let (Some(probe), Some(runner)) = (guest::have_probe(), guest::have_runner()) else { return };
    // A worker inherits the database URL and would open the database in place of the fixture's store.
    if std::env::var_os("RESTACT_DATABASE_URL").is_some() {
        crate::tests::require_artifact::skip("process isolation with RESTACT_DATABASE_URL set");
        return;
    }
    let lanes = guest::lanes(&probe, &runner, true, guest::Cfg::default()).await;
    assert!(!lanes.is_empty(), "the host binary that runs as the worker was not built");
    let mut wrong = Vec::new();
    for (name, fx) in lanes {
        let q = format!(
            "modules?verb={}/in/{{id}}:twice&kind=action&exec=public&object=allow&calls=*:run&lang=text/javascript&wall_ms=30000&fuel=50000000000",
            fx.root
        );
        let r = fx.call("POST", &q, Some(&fx.alice), Some("text/javascript"), TWICE.as_bytes().to_vec()).await;
        assert_eq!(r.status, axum::http::StatusCode::CREATED, "[{name}] deploy: {}", r.text);
        let flag_policy = json!({"read":["public"],"write":["owner", format!("sub:{}", fx.bob_s)]}).to_string();
        for (i, (cell, stored_as, value, want)) in [
            ("stored closed with a new value", Some("owner"), Some(STORED), NONE),
            ("control: nothing stored", None, None, VALUE),
            ("control: stored open with a new value", Some("public"), Some(STORED), STORED),
        ]
        .into_iter()
        .enumerate()
        {
            let (o, flag) = (fx.p(&format!("in/m{i}")), fx.p(&format!("flag{i}")));
            declared_at(&fx, &o).await;
            fx.seed(&flag, &flag_policy, json!({"x":"1"})).await;
            let path = format!("{o}:twice");
            let call = fx.call("POST", &path, Some(&fx.bob), Some("text/plain"), flag.clone().into_bytes());
            let during = async {
                let limit = Instant::now() + Duration::from_secs(25);
                while !fx.attrs(&flag).contains_key("started") {
                    assert!(Instant::now() < limit, "[{name}] {cell}: the call never got to the flag");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                if let Some(read) = stored_as {
                    let policy = json!({"read":[read],"write":["owner"],"delete":["owner"]}).to_string();
                    fx.seed(&o, &policy, json!({"x":"1"})).await;
                }
                if let Some(value) = value {
                    fx.store.put_attrs(&format!("@shared/{o}"), &shared_value(value)).expect("write");
                }
                fx.seed(&flag, &flag_policy, json!({"go":"1"})).await;
            };
            let (r, ()) = tokio::join!(call, during);
            assert_eq!(r.status, axum::http::StatusCode::OK, "[{name}] {cell}: {}", r.text);
            let answers = |w: &str| r.text.contains(&format!("{VALUE}|{w}"));
            if !answers(want) {
                wrong.push(format!("[{name}] {cell}"));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// Where the rule of a written `shared` name keeps it after the write.
#[derive(Clone, Copy, PartialEq)]
enum Now {
    Here,
    Elsewhere,
    OnObject,
}

/// A `shared` name the call wrote is its own while its rule keeps it in the record the call wrote it to. Once another
/// definition keeps it, the read is one of the store.
#[tokio::test]
async fn a_written_shared_name_that_another_definition_now_keeps_is_read_from_the_store() {
    const MINE: &str = "mine";
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let set = format!("set {MEMBER} {MINE}");
            let remove = format!("remove {MEMBER}");
            for (name, write, now, during, want) in [
                ("kept elsewhere, the object closed", &set, Now::Elsewhere, &[CLOSED_OWN][..], NONE),
                ("control: kept elsewhere, the object open", &set, Now::Elsewhere, &[], STORED),
                ("control: kept where it was, the object closed", &set, Now::Here, &[CLOSED_OWN], MINE),
                ("removed, then kept elsewhere", &remove, Now::Elsewhere, &[], STORED),
                ("control: removed, kept where it was", &remove, Now::Here, &[], NONE),
                ("then the object's own, the object closed", &set, Now::OnObject, &[CLOSED_OWN], NONE),
                ("control: then the object's own, the object open", &set, Now::OnObject, &[], STORED),
            ] {
                let w = World::new(b.store.clone(), ANCHOR[0], atomic).await;
                let w = declared(w, Kept::Shared, PUBLIC).await;
                let mut props = kept_props("shared", PUBLIC, PUBLIC);
                props.iter_mut().filter(|p| p.name == MEMBER).for_each(|p| p.acl.write = vec!["public".to_string()]);
                set_props(&w.fx, &format!("{}/{{id}}:keep", w.fx.root), props);
                let input = [write.clone(), w.fx.hold(), get(MEMBER), Via::GetAt.read(&w)];
                let pattern = format!("{}/{{id}}", w.folder);
                let begin = || start(&w.fx, &pattern, &w.o, "bob", &input);
                let change = || async {
                    if now != Now::Here {
                        // The verb's own declaration goes first: two at one depth are refused. A `shared` one is
                        // left out only once it is open (ADR-0222).
                        let keep = format!("{}/{{id}}:keep", w.fx.root);
                        let mut rest = kept_props("shared", PUBLIC, PUBLIC);
                        rest.iter_mut().filter(|p| p.name == MEMBER).for_each(|p| p.scope = "instance".to_string());
                        set_props(&w.fx, &keep, rest.clone());
                        if now == Now::Elsewhere {
                            rest.retain(|p| p.name != MEMBER);
                            set_props(&w.fx, &keep, rest);
                            another_definitions(&w, PUBLIC);
                            w.apply(&[Step::OtherShared(Some(STORED))]).await;
                        } else {
                            put(&w.fx, &w.o, json!({ MEMBER: STORED })).await;
                        }
                    }
                    w.apply(during).await;
                };
                let (call, ()) = at_gate(&w.fx, &w.fx.gate(), begin, change).await;
                let (_ended, out) = call.end();
                let case = format!("[{}] atomic={atomic} {name}", b.name);
                assert!(out.len() == input.len() && out[0] == "ok", "{case}: setup: the write");
                for (read, answer) in ["get", "get-at"].iter().zip(&out[2..]) {
                    if answer != want {
                        wrong.push(format!("{case}: {read}"));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A comparison made by a `get` before the call's first write stands after it: a later change by another is not looked
/// for again.
#[tokio::test]
async fn a_get_before_the_write_settles_what_the_later_gets_answer() {
    const CHANGE: &[Step] = &[Step::Set("x", "2"), Step::Set(MEMBER, STORED)];
    let member = get(MEMBER);
    let mut wrong = Vec::new();
    for b in backends() {
        for kept in [Kept::Bound, Kept::Held] {
            for (name, ops, at, want) in [
                ("compared before the write", vec!["get tag", "set note m", &member], 2, VALUE),
                ("control: first compared after the change", vec!["set note m", &member], 1, STORED),
            ] {
                let w = World::new(b.store.clone(), ANCHOR[0], kept == Kept::Held).await;
                let w = declared(w, kept, PUBLIC).await;
                let out = w.kept_ops(kept, &ops, &[(at, CHANGE)]).await;
                if out.last().map(String::as_str) != Some(want) {
                    wrong.push(format!("[{}] {kept:?} {name}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// What a `get` reads more where its rule names a property the call wrote, so that the stored object is asked whether
/// it takes that write.
#[tokio::test]
async fn asking_whether_the_stored_object_takes_a_write_costs_a_fixed_number_of_reads() {
    let mut wrong = Vec::new();
    for b in backends() {
        for (name, own_policy, more) in [("its own policy", true, 0), ("the folder's rule", false, 1)] {
            let mut each = Vec::new();
            for reads in [PUBLIC, NAMED] {
                let w = World::new(b.store.clone(), ANCHOR[0], false).await;
                let w = declared(w, Kept::Bound, reads).await;
                if own_policy {
                    w.apply(&[OPEN_OWN]).await;
                }
                let verb = format!("{}:run", w.o);
                let made = |n: usize| {
                    let ops = vec![get(MEMBER); n];
                    let change =
                        || rewrite(&w.fx, &w.o, |r| drop(r.insert("x".to_string(), Value::from(n.to_string()))));
                    let first = ["set editor bob".to_string()];
                    let (reads, loads, out) = window_log(&w.fx, &verb, "bob", &first, &ops, change);
                    assert!(out.iter().all(|l| l == VALUE), "[{}] {name} x{n}: the reads answer", b.name);
                    reads.len() + loads
                };
                let (two, three) = (made(2), made(3));
                each.push(three - two);
            }
            if each[1] != each[0] + more {
                wrong.push(format!("[{}] {name}: {} reads per get, {} with the question", b.name, each[0], each[1]));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong counts: {wrong:#?}");
}

/// Runs `first`, `change` and then `reads` in one call of bob's bound to `bound`, a route part of `pattern`. The
/// answers of `first` and `reads`.
async fn around<Fut: std::future::Future<Output = ()>>(
    w: &World,
    (pattern, bound): (&str, &str),
    first: &[String],
    reads: &[String],
    change: impl FnOnce() -> Fut,
) -> Vec<String> {
    let input: Vec<String> = first.iter().cloned().chain([w.fx.hold()]).chain(reads.iter().cloned()).collect();
    let begin = || start(&w.fx, pattern, bound, "bob", &input);
    let (call, ()) = at_gate(&w.fx, &w.fx.gate(), begin, change).await;
    let (_ended, mut out) = call.end();
    assert!(out.len() == input.len(), "the call ran to its end");
    out.remove(first.len());
    out
}

/// An update stores nothing where nothing is stored, so once the object is deleted it names nobody.
#[tokio::test]
async fn an_update_of_an_object_deleted_since_gives_no_read() {
    let mut wrong = Vec::new();
    for b in backends() {
        for via in GETS {
            for (name, during, want) in [("deleted", &[Step::Delete][..], NONE), ("control: still stored", &[], VALUE)]
            {
                let w = named(b.store.clone(), Member::Foreign, via, Named::default()).await;
                let ops = [format!("updateat {} editor bob", w.o), via.read(&w)];
                let out = run_via(&w, via, &ops, &[(1, during)]).await;
                assert!(out[0] == "ok", "[{}] {via:?} {name}: setup: {}", b.name, out[0]);
                if out[1] != want {
                    wrong.push(format!("[{}] {via:?} {name}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The call's writes of one object are taken or refused together, those of the verb's own `shared` values included.
/// Another definition's `shared` value is the store's to answer although the call holds a `shared` record too.
#[tokio::test]
async fn a_refused_shared_write_takes_the_other_writes_with_it() {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            for (name, reads, write, writers, want) in [
                ("the shared write no longer taken", NAMED, true, OWNER, NONE),
                ("control: the shared write taken", NAMED, true, PUBLIC, VALUE),
                ("control: no write", PUBLIC, false, PUBLIC, VALUE),
            ] {
                let w = foreign_world(b.store.clone(), reads, atomic).await;
                let keep = format!("{}/{{id}}:keep", w.folder);
                deploy_declarer(&w.fx, &keep);
                let props =
                    |writers| vec![prop("side", "shared", PUBLIC, writers), prop("editor", "instance", PUBLIC, PUBLIC)];
                set_props(&w.fx, &keep, props(PUBLIC));
                let first: &[&str] = if write { &["set side s", "set editor bob"] } else { &[] };
                let first: Vec<String> = first.iter().map(|l| l.to_string()).collect();
                let at = format!("{}/{{id}}", w.folder);
                let change = || async { set_props(&w.fx, &keep, props(writers)) };
                let out = around(&w, (&at, &w.o), &first, &[get(MEMBER)], change).await;
                let case = format!("[{}] atomic={atomic} {name}", b.name);
                assert!(out[..first.len()].iter().all(|l| l == "ok"), "{case}: setup: the writes");
                if out[first.len()] != want {
                    wrong.push(case);
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// `get-at` of the bound path of a name the call did not write: its creator's view while nothing is stored there, the
/// stored object without the call's writes afterwards.
#[tokio::test]
async fn get_at_of_a_bound_object_stored_since_leaves_the_calls_writes_out() {
    let mut wrong = Vec::new();
    for b in backends() {
        for (name, during, want) in [
            ("nothing stored", &[][..], VALUE),
            ("stored by another", &[Step::Create { editor: "alice", member: false }], NONE),
        ] {
            let shape = Named { stored: json!({"note":"n"}), ..Named::default() };
            let w = named(b.store.clone(), Member::Foreign, Via::Get, shape).await;
            w.apply(&[Step::Delete]).await;
            let ops = ["set editor bob".to_string(), Via::GetAt.read(&w)];
            if w.on_object("bob", &ops, &[(1, during)]).await != ["ok", want] {
                wrong.push(format!("[{}] {name}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A `shared` write whose name another definition keeps now is refused, and the call's other writes with it, so none of
/// them counts. Without that write, `get` counts the others and `get-at` of the bound path does not.
#[tokio::test]
async fn a_shared_write_whose_name_is_kept_elsewhere_takes_the_other_writes_with_it() {
    let mut wrong = Vec::new();
    for b in backends() {
        for (atomic, write) in [(false, true), (true, true), (false, false), (true, false)] {
            let w = World::new(b.store.clone(), ANCHOR[0], atomic).await;
            let w = declared(w, Kept::Shared, PUBLIC).await;
            let keep = format!("{}/{{id}}:keep", w.fx.root);
            let mut props = kept_props("shared", PUBLIC, PUBLIC);
            props.iter_mut().filter(|p| p.name == MEMBER).for_each(|p| p.acl.write = vec!["public".to_string()]);
            set_props(&w.fx, &keep, props.clone());
            let first: Vec<String> =
                write.then(|| format!("set {MEMBER} mine")).into_iter().chain(["set editor bob".to_string()]).collect();
            let change = || async {
                // An open `instance` declaration first: a `shared` one is left out only once it is open (ADR-0222).
                props.iter_mut().filter(|p| p.name == MEMBER).for_each(|p| p.scope = "instance".to_string());
                set_props(&w.fx, &keep, props.clone());
                props.retain(|p| p.name != MEMBER);
                set_props(&w.fx, &keep, props);
                another_definitions(&w, NAMED);
            };
            let at = format!("{}/{{id}}", w.folder);
            let reads = [get(MEMBER), Via::GetAt.read(&w)];
            let out = around(&w, (&at, &w.o), &first, &reads, change).await;
            let case = format!("[{}] atomic={atomic} write={write}", b.name);
            let (wrote, answers) = out.split_at(first.len());
            assert!(wrote.iter().all(|l| l == "ok"), "{case}: setup: the writes");
            for (read, answer, want) in
                [("get", &answers[0], if write { NONE } else { VALUE }), ("get-at", &answers[1], NONE)]
            {
                if answer != want {
                    wrong.push(format!("{case} {read}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// An object with no owner stored where the call found nothing: its declared default shows.
#[tokio::test]
async fn an_unowned_object_stored_since_answers_with_its_declared_default() {
    let mut wrong = Vec::new();
    for b in backends() {
        for (name, during, want) in [("stored", &[Step::CreateUnowned][..], STORED), ("control: absent", &[], NONE)] {
            let w = World::new(b.store.clone(), ANCHOR[0], false).await;
            let w = declared(w, Kept::Bound, PUBLIC).await;
            let mut props = kept_props("instance", PUBLIC, PUBLIC);
            let tag = props.iter_mut().find(|p| p.name == "tag").expect("declared");
            (tag.default, tag.inherit) = (Some(json!(STORED)), true);
            set_props(&w.fx, &format!("{}/{{id}}:keep", w.fx.root), props);
            w.apply(&[Step::Delete]).await;
            if w.on_object("bob", &["get tag".to_string()], &[(0, during)]).await != [want] {
                wrong.push(format!("[{}] {name}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A value inherited from a parent the call holds writes to, after a declaration changed: a parent the call creates
/// still answers, and a write the stored parent no longer takes names nobody.
#[tokio::test]
async fn a_held_parent_answers_by_the_declarations_in_force() {
    #[derive(Clone, Copy, PartialEq)]
    enum Then {
        Nothing,
        ReadersChange,
        EditorCloses,
    }
    let mut wrong = Vec::new();
    for b in backends() {
        for (name, creates, reads, then, want) in [
            ("created here, the readers change", true, PUBLIC, Then::ReadersChange, VALUE),
            ("the named reader's write no longer taken", false, NAMED, Then::EditorCloses, NONE),
            ("control: the named reader's write taken", false, NAMED, Then::Nothing, VALUE),
        ] {
            let mut w = World::new(b.store.clone(), ANCHOR[0], true).await;
            w.apply(&[Step::Open]).await;
            let ws = format!("{}/ws", w.fx.root);
            w.o = format!("{ws}/o");
            let (keep, lead) = (format!("{ws}/{{id}}:keep"), format!("{}/{{id}}:lead", w.fx.root));
            deploy_declarer(&w.fx, &keep);
            deploy_declarer(&w.fx, &lead);
            let member = |reads: &[&str]| {
                let mut member = prop(MEMBER, "instance", reads, OWNER);
                member.inherit = true;
                vec![member]
            };
            let editor = |writers: &[&str]| vec![prop("editor", "instance", PUBLIC, writers)];
            set_props(&w.fx, &keep, member(reads));
            set_props(&w.fx, &lead, editor(PUBLIC));
            put(&w.fx, &w.o, json!({"x":"1"})).await;
            let first = match creates {
                true => format!("setat {ws} {MEMBER} {VALUE}"),
                false => {
                    put(&w.fx, &ws, json!({"editor":"alice", MEMBER: VALUE})).await;
                    format!("setat {ws} editor bob")
                }
            };
            let change = || async {
                match then {
                    Then::Nothing => {}
                    Then::ReadersChange => set_props(&w.fx, &keep, member(&["public", "owner"])),
                    Then::EditorCloses => set_props(&w.fx, &lead, editor(OWNER)),
                }
            };
            let home = format!("{}/home", w.fx.root);
            put(&w.fx, &home, json!({"x":"1"})).await;
            let at = format!("{}/{{id}}", w.fx.root);
            let reads = [format!("getat {} {MEMBER}", w.o)];
            let out = around(&w, (&at, &home), &[first], &reads, change).await;
            assert!(out[0] == "ok", "[{}] {name}: setup: the write", b.name);
            if out[1] != want {
                wrong.push(format!("[{}] {name}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}
