//! A held write that its object refuses when the call commits ends the call with the code the same write gets
//! when it is made, and none of the writes the call still held are stored (ADR-0046).

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::store::{Attrs, Store};
use crate::tests::grants_tests::backends;
use crate::tests::refused_property_write_tests::{
    check, deploy_js, have_runner, none, poke, Fx, Resp, OPEN, OWNER_ONLY, OWNER_WRITES,
};

/// The size cap less what one of two VALUE-sized writes needs, so that the second no longer fits.
const PAD: usize = (1 << 20) - 6000;
const VALUE: usize = 4000;
const ANCHOR_OPEN: &str = r#"{"inherit":true,"read":["public"],"write":["owner","sub:bob"]}"#;
const ANCHOR_OWNER_WRITES: &str = r#"{"inherit":true,"read":["public"],"write":["owner"]}"#;
const ANCHOR_OWNER_ONLY: &str = r#"{"inherit":true,"read":["owner"],"write":["owner"]}"#;
/// Bob may write and not read.
const WRITE_ONLY: &str = r#"{"read":["owner"],"write":["owner","sub:bob"],"delete":["owner"]}"#;
const TEAM_READS: &str = r#"{"read":["owner","prop:team"],"write":["owner","sub:bob"],"delete":["owner"]}"#;

fn fill(n: usize) -> String {
    "x".repeat(n)
}

/// A change another request makes while the call is open: the store, the fixture's root and the written path.
type Change = fn(&Arc<dyn Store>, &str, &str);

struct Cell {
    label: &'static str,
    /// The object's members and policy before the call; absent for a creation.
    seed: Option<(Value, &'static str)>,
    /// The policy of the folder above, for a creation below one.
    anchor: Option<&'static str>,
    change: Change,
    /// The command and its arguments after the path.
    write: (&'static str, String),
    status: u16,
    code: &'static str,
}

fn cells() -> Vec<Cell> {
    let cell =
        |label, seed, change, write, status, code| Cell { label, seed, anchor: None, change, write, status, code };
    let set = || ("set", "k new".to_string());
    let big = || ("set", format!("k {}", fill(VALUE)));
    let old = || json!({"k":"old"});
    let full = || json!({"pad": fill(PAD)});
    // With `$owner`, `$policy` and the two writes a bound call makes, exactly the cap of 1024.
    let many = Value::Object((0..1020).map(|i| (format!("m{i}"), json!("1"))).collect());
    let grow: Change = |s, _, p| poke(s, p, "more", &fill(VALUE));
    let crowd: Change = |s, _, p| (0..2).for_each(|i| poke(s, p, &format!("e{i}"), "1"));
    vec![
        cell(
            "policy narrowed",
            Some((old(), OPEN)),
            |s, _, p| poke(s, p, "$policy", OWNER_WRITES),
            set(),
            403,
            "forbidden",
        ),
        cell(
            "removal, policy narrowed",
            Some((old(), OPEN)),
            |s, _, p| poke(s, p, "$policy", OWNER_WRITES),
            ("rm", "k".into()),
            403,
            "forbidden",
        ),
        cell(
            "policy hides it",
            Some((old(), OPEN)),
            |s, _, p| poke(s, p, "$policy", OWNER_ONLY),
            set(),
            404,
            "not-found",
        ),
        cell("over the size cap", Some((full(), OPEN)), grow, big(), 413, "object-too-large"),
        cell("over the size cap, unreadable", Some((full(), WRITE_ONLY)), grow, big(), 413, "object-too-large"),
        cell("over the count cap", Some((many, OPEN)), crowd, set(), 413, "object-too-large"),
        cell(
            "member list",
            Some((json!({"team":["bob"]}), OPEN)),
            |s, _, p| poke(s, p, "$policy", TEAM_READS),
            ("setj", r#"team ["bob","eve"]"#.into()),
            403,
            "forbidden",
        ),
        cell(
            "a hidden object was created there",
            None,
            |s, _, p| {
                let m: Attrs = [("$owner", "alice"), ("$policy", OWNER_ONLY), ("q", "1")]
                    .map(|(k, v)| (k.to_string(), v.into()))
                    .into_iter()
                    .collect();
                s.put_attrs(p, &m).unwrap();
            },
            set(),
            404,
            "not-found",
        ),
        Cell {
            anchor: Some(ANCHOR_OPEN),
            ..cell(
                "creation, folder narrowed",
                None,
                |s, r, _| poke(s, r, "$policy", ANCHOR_OWNER_WRITES),
                set(),
                403,
                "forbidden",
            )
        },
        Cell {
            anchor: Some(ANCHOR_OPEN),
            ..cell(
                "creation, folder hides",
                None,
                |s, r, _| poke(s, r, "$policy", ANCHOR_OWNER_ONLY),
                set(),
                404,
                "not-found",
            )
        },
    ]
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Verb {
    Native,
    Http,
}

/// The native interpreter's commands for an HTTP verb. Each change is made by the native function it composes.
const HTTP_SRC: &str = r#"function invoke(i){ var out=[]; i.split("\n").forEach(function(l){ var w=l.split(" "), r="ok"; try {
  if(w[0]==="set") obj.set(w[1],w[2]); else if(w[0]==="setat") obj.setAt(w[1],w[2],w[3]);
  else if(w[0]==="setj") obj.set(w[1],JSON.parse(w[2])); else if(w[0]==="setjat") obj.setAt(w[1],w[2],JSON.parse(w[3]));
  else if(w[0]==="rm") obj.remove(w[1]); else if(w[0]==="rmat") obj.removeAt(w[1],w[2]);
  else if(w[0]==="delat") obj.deleteAt(w[1]); else if(w[0]==="call") r=compose(w[1],w.slice(2).join(" ").split(";;").join("\n"));
  else throw new Error("unknown "+w[0]);
  } catch(e){ r="ERR:"+String(e&&e.message||e); } out.push(r); }); return out.join("\n"); }"#;

/// The fixture for a cell, with the change ready and a note of the row it leaves behind.
async fn ready(
    b: &Arc<dyn Store>,
    atomic: bool,
    verb: Verb,
    c: &Cell,
    runner: Option<&str>,
) -> (Fx, String, Arc<Mutex<Option<Attrs>>>) {
    let fx = Fx::build(b.clone(), atomic, c.anchor.is_some(), runner).await;
    for p in ["home", "aux"] {
        fx.seed(&fx.p(p), json!({"k":"0"}), OPEN);
    }
    if verb == Verb::Http {
        let extra = format!("&http=true&compose=allow&calls={}:change", fx.p("aux"));
        deploy_js(&fx, "hrun", &extra, HTTP_SRC).await;
    }
    if let Some(policy) = c.anchor {
        fx.seed(&fx.root, json!({}), policy);
    }
    let path = fx.p("x");
    if let Some((members, policy)) = &c.seed {
        fx.seed(&path, members.clone(), policy);
    }
    let left = Arc::new(Mutex::new(None));
    let (store, root, p, change, note) = (fx.st.store.clone(), fx.root.clone(), path.clone(), c.change, left.clone());
    fx.mid(move || {
        change(&store, &root, &p);
        *note.lock().unwrap() = Some(store.get_attrs(&p).unwrap_or_default());
    });
    (fx, path, left)
}

/// The refusal's text goes to the caller, so it names no object and holds no number.
fn plain_detail(r: &Resp, fx: &Fx) -> bool {
    let detail = serde_json::from_str::<Value>(&r.body).ok().and_then(|v| v["detail"].as_str().map(String::from));
    detail.is_some_and(|d| !d.is_empty() && !d.contains(&fx.root) && !d.chars().any(|c| c.is_ascii_digit()))
}

/// Every refusal that first holds at the commit, at both levels, for the bound object and for a held write to
/// another one, by a native and an HTTP verb. The same change made before the write gives the code to expect.
async fn cr_a_refusal_at_commit_ends_the_call() {
    let runner = have_runner();
    let mut bad = Vec::new();
    for b in backends() {
        for c in cells() {
            let (cmd, args) = &c.write;
            // Another object's write is judged on what is stored when it is made.
            let (fx, x, _) = ready(&b.store, false, Verb::Native, &c, None).await;
            fx.run(&fx.p("home"), "run", &format!("mid\n{cmd}at {x} {args}")).await;
            let at_call = fx.take_lines().pop().unwrap_or_default();
            check(&mut bad, at_call.contains(&format!("=> ERR:{}:", c.code)), || {
                format!("[{} {}] at the call: {:.300}", b.name, c.label, at_call)
            });
            for (verb, atomic, foreign) in [
                (Verb::Native, false, false),
                (Verb::Native, true, false),
                (Verb::Native, true, true),
                (Verb::Http, false, false),
                (Verb::Http, false, true),
            ] {
                if verb == Verb::Http && runner.is_none() {
                    continue;
                }
                let what = format!("[{} {} {verb:?} atomic={atomic} foreign={foreign}]", b.name, c.label);
                let js = runner.as_deref().filter(|_| verb == Verb::Http);
                let write = |x: &str| if foreign { format!("{cmd}at {x} {args}") } else { format!("{cmd} {args}") };
                let (fx, x, left) = ready(&b.store, atomic, verb, &c, js).await;
                let on = if foreign { fx.p("home") } else { x.clone() };
                let (name, change) = match verb {
                    Verb::Native => ("run", "mid".to_string()),
                    Verb::Http => ("hrun", format!("call {}:change mid", fx.p("aux"))),
                };
                let r = fx.run(&on, name, &format!("set mine 1\n{}\n{change}", write(&x))).await;
                let left = left.lock().unwrap().take();
                assert!(left.is_some(), "{what}: the change was never made: {} {:.300}", r.status, r.body);
                check(&mut bad, r.is(c.status, c.code), || format!("{what}: {} {:.120}", r.status, r.body));
                if !r.status.is_success() {
                    check(&mut bad, plain_detail(&r, &fx), || format!("{what} text: {:.300}", r.body));
                }
                let stored = fx.st.store.get_attrs(&x).unwrap_or_default();
                check(&mut bad, Some(&stored) == left.as_ref(), || format!("{what}: the refused object changed"));
                let home = fx.members(&fx.p("home"));
                check(&mut bad, home == json!({"k":"0"}), || format!("{what}: home holds {home}"));
            }
        }
    }
    none(&bad);
}

/// A held write to an object past the depth limit that was deleted since the call would create it.
async fn cr_a_deeper_object_deleted_since_the_call() {
    let mut bad = Vec::new();
    for b in backends() {
        let fx = Fx::new(b.store.clone(), true, None).await;
        let (home, deep) = (fx.p("home"), fx.p(&["d"; 32].join("/")));
        fx.seed(&home, json!({"k":"0"}), OPEN);
        fx.seed(&deep, json!({"k":"0"}), OPEN);
        let (store, d) = (fx.st.store.clone(), deep.clone());
        fx.mid(move || store.delete_attrs(&d).map(|_| ()).expect("delete"));
        let r = fx.run(&home, "run", &format!("set mine 1\nsetat {deep} k new\nmid")).await;
        check(&mut bad, r.is(422, "invalid-input"), || format!("[{}] {} {}", b.name, r.status, r.body));
        check(&mut bad, fx.members(&deep) == json!({}), || format!("[{}] created", b.name));
        check(&mut bad, fx.members(&home) == json!({"k":"0"}), || format!("[{}] home changed", b.name));
    }
    none(&bad);
}

/// The shared record over its size cap ends the call too, and the bound object's own write is not stored.
async fn cr_a_shared_record_over_its_cap() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let what = format!("[{} atomic={atomic}]", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let (home, rec) = (fx.p("home"), fx.shared_record());
            fx.seed(&home, json!({"k":"0"}), OPEN);
            poke(&fx.st.store, &rec, "slocked", &fill(PAD));
            let (store, key) = (fx.st.store.clone(), rec.clone());
            fx.mid(move || poke(&store, &key, "sgated", &fill(VALUE)));
            let r = fx.run(&home, "run", &format!("set mine 1\nset sh {}\nmid", fill(VALUE))).await;
            check(&mut bad, r.is(413, "object-too-large"), || format!("{what}: {} {:.120}", r.status, r.body));
            check(&mut bad, fx.members(&home) == json!({"k":"0"}), || format!("{what}: {}", fx.members(&home)));
            check(&mut bad, fx.members(&rec).get("sh").is_none(), || format!("{what}: sh is stored"));
        }
    }
    none(&bad);
}

/// No other request is needed: what a composed verb stores can leave no room for its caller's held write. The
/// child's own commit stays.
async fn cr_a_composed_verb_fills_the_object() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let what = format!("[{} atomic={atomic}]", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let home = fx.p("home");
            fx.seed(&home, json!({"pad": fill(PAD)}), OPEN);
            let v = fill(VALUE);
            let r = fx.run(&home, "run", &format!("set mine {v}\ncall {home}:kid set filler {v}")).await;
            check(&mut bad, r.is(413, "object-too-large"), || format!("{what}: {} {:.120}", r.status, r.body));
            let got = fx.members(&home);
            check(&mut bad, got.get("filler").is_some() && got.get("mine").is_none(), || {
                format!("{what}: stored {:?}", got.as_object().map(|m| m.keys().cloned().collect::<Vec<_>>()))
            });
        }
    }
    none(&bad);
}

/// A caller sees a composed verb's refused commit as the error of its call, and may go on.
async fn cr_a_parent_catches_a_childs_refused_commit() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let what = format!("[{} atomic={atomic}]", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let (home, x) = (fx.p("home"), fx.p("x"));
            fx.seed(&home, json!({}), OPEN);
            fx.seed(&x, json!({"k":"old"}), OPEN);
            let (store, p) = (fx.st.store.clone(), x.clone());
            fx.mid(move || poke(&store, &p, "$policy", OWNER_WRITES));
            let r = fx.run(&home, "run", &format!("call {x}:kid set k new;;mid\nset mine 1")).await;
            check(&mut bad, r.status == StatusCode::OK && r.body.starts_with("ERR:forbidden:"), || {
                format!("{what}: {} {}", r.status, r.body)
            });
            check(&mut bad, fx.members(&home) == json!({"mine":"1"}), || format!("{what}: {}", fx.members(&home)));
            check(&mut bad, fx.members(&x) == json!({"k":"old"}), || format!("{what}: {}", fx.members(&x)));
        }
    }
    none(&bad);
}

/// The refusal is not stored under the key: the same send runs again, and lands once its cause is gone.
async fn cr_a_refused_commit_releases_the_key() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let what = format!("[{} atomic={atomic}]", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let x = fx.p("x");
            fx.seed(&x, json!({"k":"old"}), OPEN);
            let (store, p) = (fx.st.store.clone(), x.clone());
            fx.mid(move || poke(&store, &p, "$policy", OWNER_WRITES));
            let key = format!("\"refused-{}\"", fx.root);
            let headers = [("Idempotency-Key", key.as_str())];
            let first = fx.run_as("bob", &x, "run", &headers, "set k new\nmid").await;
            check(&mut bad, first.is(403, "forbidden"), || format!("{what}: {} {}", first.status, first.body));
            poke(&fx.st.store, &x, "$policy", OPEN);
            let second = fx.run_as("bob", &x, "run", &headers, "set k new\nmid").await;
            let runs = fx.seen.runs.load(Ordering::SeqCst);
            check(&mut bad, second.status == StatusCode::OK && runs == 2, || {
                format!("{what} again: {} {} after {runs} runs", second.status, second.body)
            });
            check(&mut bad, fx.members(&x) == json!({"k":"new"}), || format!("{what}: {}", fx.members(&x)));
        }
    }
    none(&bad);
}

/// An asynchronous call ends as a failed operation with the refusal's code.
async fn cr_an_async_call_ends_as_failed() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let what = format!("[{} atomic={atomic}]", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let x = fx.p("x");
            fx.seed(&x, json!({"k":"old"}), OPEN);
            let (store, p) = (fx.st.store.clone(), x.clone());
            fx.mid(move || poke(&store, &p, "$policy", OWNER_WRITES));
            let started = fx.run_as("bob", &x, "run", &[("prefer", "respond-async")], "set k new\nmid").await;
            assert_eq!(started.status, StatusCode::ACCEPTED, "{what}: {}", started.body);
            let op: Value = serde_json::from_str(&started.body).expect("operation");
            let name = op["name"].as_str().expect("name").trim_start_matches('/').to_string();
            let mut last = op;
            for _ in 0..400 {
                let got = fx.http("GET", &format!("/{name}"), "bob", &[], "text/plain", "").await;
                last = serde_json::from_str(&got.body).unwrap_or_else(|e| panic!("{what}: {e}: {}", got.body));
                if last["done"] == json!(true) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            assert_eq!(last["done"], json!(true), "{what}: {last}");
            let failed = last.get("error").is_some_and(|e| e.to_string().contains("forbidden"));
            check(&mut bad, failed && last.get("response").is_none(), || format!("{what}: {last}"));
        }
    }
    none(&bad);
}

/// A set that holds a delete answers with the refused write's code, and deletes nothing.
async fn cr_a_set_with_a_delete_answers_the_writes_code() {
    let mut bad = Vec::new();
    for b in backends() {
        let fx = Fx::new(b.store.clone(), true, None).await;
        let (home, gone, x) = (fx.p("home"), fx.p("gone"), fx.p("x"));
        for p in [&home, &gone, &x] {
            fx.seed(p, json!({"k":"old"}), OPEN);
        }
        let (store, p) = (fx.st.store.clone(), x.clone());
        fx.mid(move || poke(&store, &p, "$policy", OWNER_WRITES));
        let r = fx.run(&home, "run", &format!("delat {gone}\nsetat {x} k new\nmid")).await;
        check(&mut bad, r.is(403, "forbidden"), || format!("[{}] {} {}", b.name, r.status, r.body));
        for p in [&home, &gone, &x] {
            check(&mut bad, fx.members(p) == json!({"k":"old"}), || format!("[{}] {p}: {}", b.name, fx.members(p)));
        }
    }
    none(&bad);
}

/// Below the atomic level a write to another object commits when it is made, so it stays when the bound one is refused.
async fn cr_a_committed_foreign_write_stays() {
    let mut bad = Vec::new();
    for b in backends() {
        let fx = Fx::new(b.store.clone(), false, None).await;
        let (x, side) = (fx.p("x"), fx.p("side"));
        fx.seed(&x, json!({"k":"old"}), OPEN);
        fx.seed(&side, json!({"k":"old"}), OPEN);
        let (store, p) = (fx.st.store.clone(), x.clone());
        fx.mid(move || poke(&store, &p, "$policy", OWNER_WRITES));
        let r = fx.run(&x, "run", &format!("set k new\nset sh 1\nsetat {side} k new\nmid")).await;
        check(&mut bad, r.is(403, "forbidden"), || format!("[{}] {} {}", b.name, r.status, r.body));
        check(&mut bad, fx.members(&side) == json!({"k":"new"}), || format!("[{}] side", b.name));
        check(&mut bad, fx.members(&x) == json!({"k":"old"}), || format!("[{}] x", b.name));
        check(&mut bad, fx.members(&fx.shared_record()) == json!({}), || {
            format!("[{}] the shared value is stored", b.name)
        });
    }
    none(&bad);
}

/// Where a pair's object is stored. All but `Plain` take no new object.
#[derive(Clone, Copy)]
enum Path {
    Plain,
    Deep,
    Hidden,
}

/// One held write, and the row another request leaves at its path while the call is open: one the caller may not
/// read, or none.
struct Pair {
    label: &'static str,
    path: Path,
    /// The row before the call, its `$owner` and `$policy` included.
    seed: Value,
    hidden: Value,
    /// The folder's policy before the call, and while it is open.
    folder: Option<(&'static str, &'static str)>,
    /// The command; `@` is the path.
    bound: &'static str,
    foreign: &'static str,
    status: u16,
    code: &'static str,
}

fn row_of(v: &Value) -> Attrs {
    v.as_object().expect("object").iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// A set at a path that takes no new object. The row is hidden by its own `policy`, or has no owner and is hidden by
/// what the `folder`'s policy becomes.
fn refused_path(path: Path, label: &'static str, policy: Option<&str>, folder: Option<&'static str>) -> Pair {
    let row = |policy: Option<&str>| match policy {
        Some(p) => json!({"$owner":"alice","$policy":p,"k":"old"}),
        None => json!({"k":"old"}),
    };
    Pair {
        label,
        path,
        seed: row(policy.map(|_| OPEN)),
        hidden: row(policy),
        folder: folder.map(|f| (ANCHOR_OPEN, f)),
        bound: "set k new",
        foreign: "setat @ k new",
        status: 422,
        code: "invalid-input",
    }
}

fn pairs() -> Vec<Pair> {
    let keeper = |policy: &str| json!({"$owner":"alice","$policy":policy,"keeper":"bob"});
    let plain = |policy: &str| json!({"$owner":"alice","$policy":policy,"k":"old"});
    vec![
        Pair {
            label: "a property's own list",
            path: Path::Plain,
            seed: keeper(OPEN),
            hidden: keeper(OWNER_ONLY),
            folder: None,
            bound: "set gated v",
            foreign: "setat @ gated v",
            status: 403,
            code: "forbidden",
        },
        Pair {
            label: "an update",
            path: Path::Plain,
            seed: plain(OPEN),
            hidden: plain(OWNER_ONLY),
            folder: None,
            bound: "upd @ k new",
            foreign: "upd @ k new",
            status: 409,
            code: "conflict",
        },
        Pair {
            label: "an update of a row with no owner",
            path: Path::Plain,
            seed: json!({"k":"old"}),
            hidden: json!({"k":"old"}),
            folder: Some((ANCHOR_OPEN, ANCHOR_OWNER_ONLY)),
            bound: "upd @ k new",
            foreign: "upd @ k new",
            status: 409,
            code: "conflict",
        },
        refused_path(Path::Deep, "past the depth limit, the folder's policy cannot be read", None, Some("{")),
        refused_path(Path::Deep, "past the depth limit", Some(OWNER_ONLY), None),
        refused_path(Path::Deep, "past the depth limit, a row with no owner", None, Some(ANCHOR_OWNER_ONLY)),
        refused_path(Path::Hidden, "a hidden character, the folder's policy cannot be read", None, Some("{")),
        refused_path(Path::Hidden, "a hidden character", Some(OWNER_ONLY), None),
        refused_path(Path::Hidden, "a hidden character, a row with no owner", None, Some(ANCHOR_OWNER_ONLY)),
    ]
}

/// What one side of a pair answers, without the fixture's own names, and how often a repeated key ran the verb.
async fn answer_of(b: &Arc<dyn Store>, atomic: bool, foreign: bool, c: &Pair, after: Option<&Value>) -> (Resp, String) {
    let fx = Fx::build(b.clone(), atomic, c.folder.is_some(), None).await;
    if let Some((before, _)) = c.folder {
        fx.seed(&fx.root, json!({}), before);
    }
    fx.seed(&fx.p("home"), json!({"k":"0"}), OPEN);
    let x = match c.path {
        Path::Plain => fx.p("x"),
        Path::Deep => fx.p(&["d"; 32].join("/")),
        Path::Hidden => fx.p("x\u{200b}"),
    };
    if matches!(c.path, Path::Deep) {
        fx.run_below(x.rsplit_once('/').expect("a folder").0);
    }
    fx.st.store.put_attrs(&x, &row_of(&c.seed)).expect("seed");
    let (store, root, p) = (fx.st.store.clone(), fx.root.clone(), x.clone());
    let (folder, row) = (c.folder.map(|f| f.1), after.map(row_of));
    fx.mid(move || {
        if let Some(policy) = folder {
            poke(&store, &root, "$policy", policy);
        }
        match &row {
            Some(row) => store.put_attrs(&p, row).expect("hide"),
            None => store.delete_attrs(&p).map(|_| ()).expect("delete"),
        }
    });
    let on = if foreign { fx.p("home") } else { x.replace('\u{200b}', "%E2%80%8B") };
    let ops = format!("{}\nmid", if foreign { c.foreign } else { c.bound }.replace('@', &x));
    let key = format!("\"pair-{}\"", fx.root);
    let headers = [("Idempotency-Key", key.as_str())];
    let first = fx.run_as("bob", &on, "run", &headers, &ops).await;
    let held = fx.st.store.get_attrs(&x).unwrap_or_default();
    assert_eq!(held, after.map(row_of).unwrap_or_default(), "{}: the refused write is stored", c.label);
    fx.run_as("bob", &on, "run", &headers, &ops).await;
    let runs = fx.seen.runs.load(Ordering::SeqCst);
    let mut names: Vec<String> = first.headers.iter().map(|(k, v)| format!("{k}: {v:?}")).collect();
    names.sort();
    let all = format!("{} {} {names:?} {runs} runs", first.status, first.body).replace(&fx.root, "ROOT");
    (first, all)
}

/// A caller who may not read the object gets what the same write gets with nothing stored there.
async fn cr_an_unreadable_object_answers_as_an_empty_path() {
    let mut bad = Vec::new();
    for b in backends() {
        for c in pairs() {
            for (atomic, foreign) in [(false, false), (true, false), (true, true)] {
                let what = format!("[{} {} atomic={atomic} foreign={foreign}]", b.name, c.label);
                let (empty, expect) = answer_of(&b.store, atomic, foreign, &c, None).await;
                check(&mut bad, empty.is(c.status, c.code), || format!("{what} empty: {expect:.400}"));
                let (_, got) = answer_of(&b.store, atomic, foreign, &c, Some(&c.hidden)).await;
                check(&mut bad, got == expect, || format!("{what}:\n  got  {got:.400}\n  want {expect:.400}"));
            }
        }
    }
    none(&bad);
}

/// A refused creation takes no place in the caller's object count.
async fn cr_a_refused_creation_is_not_counted() {
    let mut bad = Vec::new();
    for b in backends() {
        for (atomic, foreign) in [(false, false), (true, false), (true, true)] {
            let what = format!("[{} atomic={atomic} foreign={foreign}]", b.name);
            let fx = Fx::build(b.store.clone(), atomic, true, None).await;
            let who = format!("eve{}", fx.root);
            let open = ANCHOR_OPEN.replace("bob", &who);
            fx.seed(&fx.root, json!({}), &open);
            fx.seed(&fx.p("home"), json!({"k":"0"}), OPEN);
            let (store, root) = (fx.st.store.clone(), fx.root.clone());
            fx.mid(move || poke(&store, &root, "$policy", ANCHOR_OWNER_WRITES));
            let x = fx.p("x");
            let on = if foreign { fx.p("home") } else { x.clone() };
            let ops = if foreign { format!("setat {x} k new\nmid") } else { "set k new\nmid".to_string() };
            let count = || fx.st.store.owner_object_count(&who).expect("count");
            let r = fx.run_as(&who, &on, "run", &[], &ops).await;
            check(&mut bad, r.is(403, "forbidden") && count() == 0, || {
                format!("{what}: {} {} counts {}", r.status, r.body, count())
            });
            poke(&fx.st.store, &fx.root, "$policy", &open);
            let r = fx.run_as(&who, &on, "run", &[], &ops).await;
            check(&mut bad, r.status == StatusCode::OK && count() == 1, || {
                format!("{what} control: {} {} counts {}", r.status, r.body, count())
            });
        }
    }
    none(&bad);
}

macro_rules! cases {
    ($($name:ident => $case:ident,)+) => {
        $(
            #[test]
            fn $name() {
                crate::tests::test_support::run_isolated_async_cases!(unpaused; $case);
            }
        )+
    };
}

cases! {
    commit_refusal_each_cause => cr_a_refusal_at_commit_ends_the_call,
    commit_refusal_depth => cr_a_deeper_object_deleted_since_the_call,
    commit_refusal_unreadable => cr_an_unreadable_object_answers_as_an_empty_path,
    commit_refusal_count => cr_a_refused_creation_is_not_counted,
    commit_refusal_shared_record => cr_a_shared_record_over_its_cap,
    commit_refusal_composed_fill => cr_a_composed_verb_fills_the_object,
    commit_refusal_caught => cr_a_parent_catches_a_childs_refused_commit,
    commit_refusal_key => cr_a_refused_commit_releases_the_key,
    commit_refusal_async => cr_an_async_call_ends_as_failed,
    commit_refusal_with_delete => cr_a_set_with_a_delete_answers_the_writes_code,
    commit_refusal_foreign_stays => cr_a_committed_foreign_write_stays,
}
