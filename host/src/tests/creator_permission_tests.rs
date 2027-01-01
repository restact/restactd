//! What a creator may do below a folder: the matcher `creator` in `write` and `delete` of a `$policy` with
//! `inherit: true`, and who a frame with lent or delegated authority is.
//!
//! `ops` owns the folder, `mo` moderates, `mia` and `max` are members and `""` is no credential. Stored objects are
//! planted with their `$owner`, except where the creation itself is the subject. The script verbs need the JavaScript
//! runner and the probe verbs `obj_probe.wasm`.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::policy::ObjectBinding;
use crate::tests::binding_write_gate_1834_tests::mutate_every_way;
use crate::tests::create_permission_tests::{
    bearer, folder_policy, isolated, local, send_as, verdict, with_probe, Cfg, Change, Out, Site, World, ATOMIC,
    MEMBERS, PLAIN, REMOVALS, STORES,
};
use crate::tests::grants_exchange_tests::{ok, xchg, ACCESS_TYPE};
use crate::tests::grants_tests::{create, token, uniq};

/// The policy of the board: members read and create, its owner, a moderator and the creator change and delete.
fn board() -> Value {
    let mut p = folder_policy(MEMBERS);
    p["write"] = json!(["owner", "role:moderator", "creator"]);
    p["delete"] = json!(["owner", "role:moderator", "creator"]);
    p
}

/// The board's lists without `create`, for rows that create nothing and must hold on a server that refuses it.
fn board_without_create() -> Value {
    let mut p = board();
    p.as_object_mut().unwrap().remove("create");
    p
}

/// The stores in this process, or the worker processes.
#[derive(Clone, Copy, PartialEq)]
enum Place {
    Stores,
    Workers,
}

async fn at(cfg: Cfg, place: Place) -> Option<Vec<World>> {
    let all = match place {
        Place::Stores => local(Cfg { all_stores: true, ..cfg })?,
        Place::Workers => vec![isolated(cfg)?],
    };
    with_probe(all).await
}

/// Deploys a script verb as `who`.
async fn script(w: &World, who: &str, route: &str, extra: &str, source: &str) {
    let uri = format!(
        "/act/modules?verb={route}&kind=action&exec=public&object=allow&event=deny&wall_ms=30000&fuel=5000000000{extra}"
    );
    let r = w.send(who, "POST", uri, "text/javascript", source.as_bytes().to_vec()).await;
    assert!(r.status.is_success(), "[{}] control: deploy {route}: {}", w.name, r.brief());
}

/// The removals and the update the probe verb has no command for. The input is the command and, where it acts on
/// another object, its path.
const EDIT: &str = r#"
function invoke(i) {
  var a = i.split(" ");
  if (a[0] === "remove") obj.remove("k");
  else if (a[0] === "removeat") obj.removeAt(a[1], "k");
  else if (a[0] === "delete") obj.delete();
  else if (a[0] === "rmbytes") obj.removeBytes();
  else if (a[0] === "updateat") obj.updateAt(a[1], "k", "new");
  else if (a[0] === "updateatif") obj.updateAtIf(a[1], "k", "new", "old");
  else throw new Error("no such command");
  return "done";
}
"#;

async fn with_edit(all: &[World]) {
    for w in all {
        for prefix in ["tool", "board"] {
            script(w, "ops", &format!("{}/{prefix}/%7Bid%7D:edit", w.tag), "", EDIT).await;
        }
    }
}

/// One way to change or remove a stored object.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Act {
    Probe(Change),
    /// A command of [`EDIT`] on the bound object.
    Bound(&'static str),
    /// A command of [`EDIT`] on another object.
    Foreign(&'static str),
}

const BOUND_DELETE: Act = Act::Bound("delete");
const REMOVE: Act = Act::Bound("remove");
const REMOVE_BYTES: Act = Act::Bound("rmbytes");

/// Every write that is no removal.
fn writes(w: &World) -> Vec<Act> {
    let mut acts: Vec<Act> = w.sites().map(|s| Act::Probe(Change::Write(s))).collect();
    acts.push(Act::Foreign("updateat"));
    // Refused under `atomic-invocation`, as `set-at-if` is.
    if !w.atomic {
        acts.push(Act::Foreign("updateatif"));
    }
    acts
}

/// Every removal: of the object, of a property and of a binary value.
fn removals() -> Vec<Act> {
    let mut acts: Vec<Act> = REMOVALS.into_iter().map(Act::Probe).collect();
    acts.extend([BOUND_DELETE, REMOVE, Act::Foreign("removeat"), REMOVE_BYTES]);
    acts
}

impl Act {
    fn needs_bytes(self) -> bool {
        matches!(self, Act::Probe(Change::RemoveBytesAt) | REMOVE_BYTES)
    }

    async fn run(self, w: &World, who: &str, path: &str) -> Out {
        let post = |on: String, command: String| {
            w.send(who, "POST", format!("/act/{on}:edit"), "text/plain", command.into_bytes())
        };
        match self {
            Act::Probe(change) => w.change(who, change, path).await,
            Act::Bound(command) => post(path.to_string(), command.to_string()).await,
            Act::Foreign(command) => post(w.path("tool/x"), format!("{command} {path}")).await,
        }
    }

    /// Notes an act that did not end as it should. A refusal changes nothing in the store.
    async fn expect(self, w: &World, who: &str, path: &str, admitted: bool, wrong: &mut Vec<String>) {
        let before = w.stored(path);
        let r = self.run(w, who, path).await;
        let changed = w.stored(path) != before;
        let refused = r.status == StatusCode::FORBIDDEN;
        let right = if admitted { r.status.is_success() && changed } else { refused && !changed };
        if !right {
            let want = if admitted { "done" } else { "forbidden and unchanged" };
            let got = if changed { "changed" } else { "unchanged" };
            wrong.push(format!("[{}] {who} {self:?}: want {want}, got {} and {got}", w.name, r.brief()));
        }
    }
}

/// A member changes what she created, another member does not, and a moderator does.
async fn own_object(cfg: Cfg, place: Place, removing: bool) {
    let Some(all) = at(Cfg { js: true, ..cfg }, place).await else { return };
    with_edit(&all).await;
    let mut wrong = Vec::new();
    for w in &all {
        let folder = w.folder("board", board(), &mut wrong).await;
        let acts = if removing { removals() } else { writes(w) };
        for (i, act) in acts.into_iter().enumerate() {
            // The refused caller goes first: what he may not do leaves the object as it is.
            for (who, admitted) in [("max", false), ("mia", true), ("mo", true)] {
                let path = format!("{folder}/o{i}-{who}");
                w.object(&path, "mia", act.needs_bytes()).await;
                act.expect(w, who, &path, admitted, &mut wrong).await;
            }
        }
    }
    verdict(wrong);
}

macro_rules! own_object_tests {
    ($($name:ident: $cfg:expr, $place:ident, $removing:expr;)*) => {$(
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn $name() {
            own_object($cfg, Place::$place, $removing).await;
        }
    )*};
}

own_object_tests! {
    creator_writes_her_own_object_on_every_store: PLAIN, Stores, false;
    creator_writes_her_own_object_on_every_store_atomic: ATOMIC, Stores, false;
    creator_writes_her_own_object_in_workers: PLAIN, Workers, false;
    creator_writes_her_own_object_in_workers_atomic: ATOMIC, Workers, false;
    creator_removes_her_own_object_on_every_store: PLAIN, Stores, true;
    creator_removes_her_own_object_on_every_store_atomic: ATOMIC, Stores, true;
    creator_removes_her_own_object_in_workers: PLAIN, Workers, true;
    creator_removes_her_own_object_in_workers_atomic: ATOMIC, Workers, true;
}

/// What `creator` admits nobody to: another's object, the folder, and objects without a signed-in creator.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn creator_admits_to_no_object_but_the_callers_own() {
    let Some(mut all) = local(STORES) else { return };
    all.extend(isolated(PLAIN));
    let Some(all) = with_probe(all).await else { return };
    let mut wrong = Vec::new();
    for w in &all {
        let folder = w.path("board");
        w.plant(&folder, Some("ops"), Some(board_without_create()), &[("k", "old")]);
        // The first row is the control: the caller's own object.
        let owners: [(&str, Option<Value>); 7] = [
            ("her own", Some(json!("mia"))),
            ("another", Some(json!("max"))),
            ("anonymous", Some(json!("anonymous"))),
            ("none", None),
            ("number", Some(json!(7))),
            ("list", Some(json!(["mia"]))),
            ("empty", Some(json!(""))),
        ];
        for (kind, owner) in owners {
            // A `$owner` that is no string leaves the policy unresolvable, for a moderator too.
            let malformed = owner.as_ref().is_some_and(|o| !o.is_string());
            let acts =
                [Change::Write(Site::Put), Change::Write(Site::SetAt), Change::Write(Site::BoundSet), Change::Delete];
            for (i, change) in acts.into_iter().enumerate() {
                for who in ["mia", "mo"] {
                    let admitted = who == "mo" || owner == Some(json!("mia"));
                    let path = format!("{folder}/{}{i}-{who}", kind.replace(' ', "-"));
                    let mut attrs = crate::store::Attrs::from([("k".to_string(), json!("old"))]);
                    if let Some(owner) = &owner {
                        attrs.insert("$owner".to_string(), owner.clone());
                    }
                    w.store.put_attrs(&path, &attrs).expect("plant");
                    if malformed {
                        let before = w.stored(&path);
                        let r = w.change(who, change, &path).await;
                        // A write over a stored record with no resolvable policy answers `503` (ADR-0136 D6).
                        let unresolved = r.status == StatusCode::SERVICE_UNAVAILABLE && r.text.contains("unavailable");
                        if !(r.status.is_client_error() || unresolved) || w.stored(&path) != before {
                            wrong.push(format!("[{}] {who} {change:?}, owner {kind}: {}", w.name, r.brief()));
                        }
                    } else {
                        Act::Probe(change).expect(w, who, &path, admitted, &mut wrong).await;
                    }
                }
            }
        }
        // Nor does the word reach an anonymous caller at an object `anonymous` owns.
        let path = format!("{folder}/by-nobody");
        w.plant(&path, Some("anonymous"), None, &[("k", "old")]);
        for (site, status) in [
            (Site::Put, StatusCode::UNAUTHORIZED),
            (Site::SetAt, StatusCode::NOT_FOUND),
            (Site::BoundSet, StatusCode::NOT_FOUND),
        ] {
            w.expect("", site, &path, Some(status), &mut wrong).await;
        }
        // The folder itself is its owner's.
        for change in [Change::Write(Site::Put), Change::Write(Site::SetAt), Change::Delete] {
            Act::Probe(change).expect(w, "mia", &folder, false, &mut wrong).await;
        }
        Act::Probe(Change::Write(Site::Put)).expect(w, "ops", &folder, true, &mut wrong).await;
    }
    verdict(wrong);
}

async fn reown(cfg: Cfg, place: Place) {
    let Some(mut all) = at(cfg, place).await else { return };
    let mut wrong = Vec::new();
    for w in &mut all {
        Arc::get_mut(&mut w.st).expect("state").reown_policy = Some(crate::policy::parse_subjects(&["sub:op".into()]));
        let folder = w.folder("board", board(), &mut wrong).await;
        let path = format!("{folder}/post");
        w.plant(&path, Some("mia"), None, &[("k", "old")]);
        let body = json!({ "from": "mia", "to": "max", "path": path, "subtree": false, "dryRun": false });
        let r = w.send("op", "POST", "/admin/reown".into(), "application/json", body.to_string().into_bytes()).await;
        assert!(r.status.is_success(), "[{}] control: reown: {}", w.name, r.brief());
        assert_eq!(w.stored(&path).get("$owner"), Some(&json!("max")), "[{}] control: the new owner", w.name);
        for change in [Change::Write(Site::Put), Change::Write(Site::SetAt), Change::Delete] {
            Act::Probe(change).expect(w, "mia", &path, false, &mut wrong).await;
        }
        for change in [Change::Write(Site::Put), Change::Write(Site::SetAt), Change::Delete] {
            let path = format!("{folder}/{}", uniq("p"));
            w.plant(&path, Some("max"), None, &[("k", "old")]);
            Act::Probe(change).expect(w, "max", &path, true, &mut wrong).await;
        }
        // The reowned object itself: its new owner writes it, then deletes it.
        for change in [Change::Write(Site::Put), Change::Write(Site::SetAt)] {
            let mut attrs = w.stored(&path);
            attrs.insert("k".to_string(), json!("old"));
            w.store.put_attrs(&path, &attrs).expect("plant");
            Act::Probe(change).expect(w, "max", &path, true, &mut wrong).await;
        }
        Act::Probe(Change::Delete).expect(w, "max", &path, true, &mut wrong).await;
    }
    verdict(wrong);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_reown_creator_is_the_new_owner_on_every_store() {
    reown(PLAIN, Place::Stores).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_reown_creator_is_the_new_owner_in_workers() {
    reown(PLAIN, Place::Workers).await;
}

/// `creator` in one of the two lists gives what that list gives and no more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn creator_in_one_list_gives_no_right_of_the_other() {
    let cfg = Cfg { js: true, ..PLAIN };
    let Some(mut all) = local(cfg) else { return };
    all.extend(isolated(cfg));
    let Some(all) = with_probe(all).await else { return };
    with_edit(&all).await;
    let mut wrong = Vec::new();
    for w in &all {
        for (folder, list, write_gives) in [("board", "write", true), ("board/del", "delete", false)] {
            let mut p = folder_policy(None);
            p[list] = json!(["owner", "creator"]);
            let folder = w.folder(folder, p, &mut wrong).await;
            let changes = [Act::Probe(Change::Write(Site::Put)), Act::Probe(Change::Write(Site::SetAt)), REMOVE];
            let changes = changes.into_iter().chain([REMOVE_BYTES]);
            let deletes = [Act::Probe(Change::Delete), Act::Probe(Change::DeleteAt), BOUND_DELETE];
            let acts = changes.map(|a| (a, write_gives)).chain(deletes.map(|a| (a, !write_gives)));
            for (i, (act, admitted)) in acts.enumerate() {
                let path = format!("{folder}/o{i}");
                w.object(&path, "mia", act.needs_bytes()).await;
                act.expect(w, "mia", &path, admitted, &mut wrong).await;
            }
            for site in [Site::Put, Site::SetAt] {
                let path = format!("{folder}/{}", uniq("n"));
                w.expect("mia", site, &path, Some(StatusCode::FORBIDDEN), &mut wrong).await;
            }
        }
        // Alone in `write`, in a folder without `create`, `creator` admits nobody to a creation.
        let mut p = folder_policy(None);
        p["write"] = json!(["creator"]);
        let alone = w.folder("board/alone", p, &mut wrong).await;
        for who in ["mia", "ops"] {
            for site in [Site::Put, Site::SetAt] {
                let path = format!("{alone}/{}", uniq("n"));
                w.expect(who, site, &path, Some(StatusCode::FORBIDDEN), &mut wrong).await;
            }
        }
    }
    verdict(wrong);
}

/// A host without authentication has anonymous callers alone, and `creator` admits none of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_authentication_creator_admits_no_anonymous_caller() {
    let Some(mut all) = local(PLAIN) else { return };
    all.extend(isolated(PLAIN));
    let Some(mut all) = with_probe(all).await else { return };
    let mut wrong = Vec::new();
    for w in &mut all {
        Arc::get_mut(&mut w.st).expect("state").jwt_secret = None;
        let folder = w.path("board");
        w.plant(&folder, Some("ops"), Some(board_without_create()), &[]);
        let open = w.path("open");
        let public = json!({ "inherit": true, "read": ["public"], "write": ["public"], "delete": ["public"] });
        w.plant(&open, Some("ops"), Some(public), &[]);
        let acts = [Change::Write(Site::Put), Change::Write(Site::SetAt), Change::Delete];
        for (i, change) in acts.into_iter().enumerate() {
            for (kind, owner) in [("anonymous", Some("anonymous")), ("none", None)] {
                let path = format!("{folder}/{kind}{i}");
                w.plant(&path, owner, None, &[("k", "old")]);
                let before = w.stored(&path);
                let r = w.change("", change, &path).await;
                if r.status.is_success() || w.stored(&path) != before {
                    wrong.push(format!("[{}] {change:?} at {kind}: {}", w.name, r.brief()));
                }
            }
            // The control: the same caller changes what a folder gives to everybody.
            let path = format!("{open}/o{i}");
            w.plant(&path, Some("anonymous"), None, &[("k", "old")]);
            Act::Probe(change).expect(w, "", &path, true, &mut wrong).await;
        }
    }
    verdict(wrong);
}

/// A stored `creator` that no folder's rule hands down admits nobody, the object's owner included.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stored_creator_where_it_is_not_taken_admits_nobody() {
    let Some(mut all) = local(STORES) else { return };
    all.extend(isolated(PLAIN));
    let Some(all) = with_probe(all).await else { return };
    let mut wrong = Vec::new();
    let acts = [
        Change::Write(Site::Put),
        Change::Write(Site::SetAt),
        Change::Write(Site::BoundSet),
        Change::Write(Site::PutBinary),
        Change::Delete,
    ];
    let policy = |inherit: Option<Value>, list: &str| {
        let mut p = json!({ "read": ["public"], "write": [list], "delete": [list] });
        if let Some(inherit) = inherit {
            p["inherit"] = inherit;
        }
        p
    };
    for w in &all {
        // Each row is the object's own `$policy`, with nothing stored at `board`. The last is the control.
        let rows = [
            ("no inherit", policy(None, "creator"), false),
            ("inherit false", policy(Some(json!(false)), "creator"), false),
            ("inherit read", policy(Some(json!(["read"])), "creator"), false),
            ("the owner", policy(None, "owner"), true),
        ];
        for (n, (label, policy, admitted)) in rows.into_iter().enumerate() {
            for (i, change) in acts.into_iter().enumerate() {
                let path = w.path(&format!("board/{n}-{i}"));
                w.plant(&path, Some("mia"), Some(policy.clone()), &[("k", "old")]);
                let r = w.send("mia", "GET", format!("/act/{path}?meta=access"), "", Vec::new()).await;
                let body: Value = serde_json::from_str(&r.text).unwrap_or_default();
                if body["write"] != json!(admitted) || body["delete"] != json!(admitted) {
                    wrong.push(format!("[{}] {label}: ?meta=access: {}", w.name, r.brief()));
                }
                Act::Probe(change).expect(w, "mia", &path, admitted, &mut wrong).await;
            }
        }
        // In `read` and `create` of a folder.
        let folder = w.path("board");
        let rules = json!({
            "inherit": true,
            "read": ["role:moderator", "creator"],
            "write": ["role:moderator"],
            "create": ["creator"],
        });
        w.plant(&folder, Some("ops"), Some(rules), &[]);
        let post = format!("{folder}/post");
        w.plant(&post, Some("mia"), None, &[("k", "old")]);
        let r = w.send("mia", "GET", format!("/act/{post}"), "", Vec::new()).await;
        if r.status != StatusCode::NOT_FOUND {
            wrong.push(format!("[{}] creator in read: {}", w.name, r.brief()));
        }
        for site in [Site::Put, Site::SetAt, Site::BoundSet] {
            let path = format!("{folder}/{}", uniq("n"));
            let r = w.write("mia", site, &path).await;
            if r.status.is_success() || !w.stored(&path).is_empty() {
                wrong.push(format!("[{}] creator in create, {site:?}: {}", w.name, r.brief()));
            }
        }
        Act::Probe(Change::Write(Site::Put)).expect(w, "mo", &post, true, &mut wrong).await;
        // The control: the same caller creates there once `create` names her role.
        let rules = json!({
            "inherit": true,
            "read": ["role:moderator", "creator"],
            "write": ["role:moderator"],
            "create": ["role:member"],
        });
        w.plant(&folder, Some("ops"), Some(rules), &[]);
        for site in [Site::Put, Site::SetAt, Site::BoundSet] {
            let path = format!("{folder}/{}", uniq("n"));
            w.expect("mia", site, &path, None, &mut wrong).await;
        }
    }
    verdict(wrong);
}

/// On a server without folder rules a stored folder hands nothing down: `creator` is the folder's owner on the folder
/// alone, and an object below it is its owner's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_folder_rules_a_folders_creator_gives_nothing_below_it() {
    let cfg = Cfg { inherit: false, ..STORES };
    let Some(mut all) = local(cfg) else { return };
    all.extend(isolated(cfg));
    let Some(all) = with_probe(all).await else { return };
    let mut wrong = Vec::new();
    let rules = json!({ "inherit": true, "read": ["public"], "write": ["creator"], "delete": ["creator"] });
    for w in &all {
        let folder = w.path("board");
        let acts = [Site::Put, Site::SetAt, Site::BoundSet, Site::PutBinary].map(Change::Write);
        for (i, change) in acts.into_iter().chain([Change::Delete]).enumerate() {
            w.plant(&folder, Some("ops"), Some(rules.clone()), &[("k", "old")]);
            let post = format!("{folder}/post{i}");
            w.plant(&post, Some("mia"), None, &[("k", "old")]);
            // The post is its owner's alone, and hidden from the rest.
            for who in ["max", "mo", "ops"] {
                let before = w.stored(&post);
                let r = w.change(who, change, &post).await;
                if r.status != StatusCode::NOT_FOUND || w.stored(&post) != before {
                    wrong.push(format!("[{}] {who} {change:?} at the post: {}", w.name, r.brief()));
                }
            }
            Act::Probe(change).expect(w, "mia", &post, true, &mut wrong).await;
            // No probe verb is bound at the folder itself.
            if change != Change::Write(Site::BoundSet) {
                for (who, admitted) in [("mia", false), ("ops", true)] {
                    Act::Probe(change).expect(w, who, &folder, admitted, &mut wrong).await;
                }
            }
        }
    }
    verdict(wrong);
}

/// `creator` with blanks around it, twice, or alone in its list is the same word.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_forms_of_creator_a_folder_takes() {
    let Some(mut all) = local(STORES) else { return };
    all.extend(isolated(PLAIN));
    let Some(all) = with_probe(all).await else { return };
    let mut wrong = Vec::new();
    for w in &all {
        let forms = [json!([" creator "]), json!(["creator", "creator"]), json!(["creator"])];
        for (n, list) in forms.into_iter().enumerate() {
            let folder = w.path(&format!("f{n}"));
            let rules = json!({ "inherit": true, "read": ["public"], "write": list, "delete": list });
            let r = w.put("ops", &folder, &json!({ "$policy": rules })).await;
            if !r.status.is_success() {
                wrong.push(format!("[{}] {list} is accepted: {}", w.name, r.brief()));
                continue;
            }
            let acts = [Site::Put, Site::SetAt, Site::PutBinary].map(Change::Write);
            for (i, change) in acts.into_iter().chain([Change::Delete]).enumerate() {
                let post = format!("{folder}/p{i}");
                w.plant(&post, Some("mia"), None, &[("k", "old")]);
                for (who, admitted) in [("max", false), ("mia", true)] {
                    Act::Probe(change).expect(w, who, &post, admitted, &mut wrong).await;
                }
            }
        }
    }
    verdict(wrong);
}

/// `creator` is no right to read the policy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_creator_reads_no_policy() {
    let Some(all) = local(STORES) else { return };
    let mut wrong = Vec::new();
    for w in &all {
        let folder = w.folder("board", board(), &mut wrong).await;
        let post = format!("{folder}/post");
        w.plant(&post, Some("mia"), None, &[("k", "old")]);
        for path in [&post, &folder] {
            for (who, status) in [
                ("mia", StatusCode::NOT_FOUND),
                ("max", StatusCode::NOT_FOUND),
                ("mo", StatusCode::NOT_FOUND),
                ("", StatusCode::NOT_FOUND),
                ("ops", StatusCode::OK),
            ] {
                let r = w.send(who, "GET", format!("/act/{path}?meta=policy"), "", Vec::new()).await;
                if r.status != status {
                    wrong.push(format!("[{}] {who:?} ?meta=policy of {path}: {}", w.name, r.brief()));
                }
            }
        }
    }
    verdict(wrong);
}

/// Makes the one write its input names, then waits for `go` on the flag: `flag|command|path`.
const HELD_CHANGE: &str = r#"
function invoke(i) {
  var a = i.split("|");
  if (a[1] === "set") obj.set("k", "v");
  else if (a[1] === "remove") obj.remove("k");
  else if (a[1] === "delete") obj.delete();
  else if (a[1] === "setat") obj.setAt(a[2], "k", "v");
  else if (a[1] === "updateat") obj.updateAt(a[2], "k", "v");
  else if (a[1] === "removeat") obj.removeAt(a[2], "k");
  else if (a[1] === "deleteat") obj.deleteAt(a[2]);
  else throw new Error("no such command");
  log("paused at " + a[0]);
  while (String(obj.getAt(a[0], "go") || "") !== "1") {}
  return "met";
}
"#;

/// Holds an author's write to her own object, and passes the object to another member before the call commits where
/// `passes` says so. A command that ends in `at` runs on another object.
async fn held_change(w: &World, command: &str, passes: bool, wrong: &mut Vec<String>) {
    let target = format!("{}/{}", w.path("board"), uniq("r"));
    let flag = w.path(&uniq("flag"));
    w.plant(&target, Some("mia"), None, &[("k", "old")]);
    let on = if command.ends_with("at") { w.path("tool/x") } else { target.clone() };
    let what = format!("[{}] {command}, passes={passes}", w.name);
    let input = format!("{flag}|{command}|{target}");
    let Some(call) = w.hold(&on, &flag, input, &what, wrong).await else { return };
    if passes {
        w.plant(&target, Some("max"), None, &[("k", "theirs")]);
    }
    let theirs = w.stored(&target);
    let r = w.release(&flag, call, &what).await;
    let stored = w.stored(&target);
    let right = if passes {
        // A delete refused at the commit says so. A refused set of puts alone is discarded silently (ADR-0046).
        let answered = match command.starts_with("delete") {
            true => r.status == StatusCode::FORBIDDEN,
            false => r.status.is_success(),
        };
        stored == theirs && answered
    } else {
        let done = match command {
            "delete" | "deleteat" => stored.is_empty(),
            "remove" | "removeat" => !stored.is_empty() && !stored.contains_key("k"),
            _ => stored.get("k") == Some(&json!("v")),
        };
        r.status.is_success() && done
    };
    if !right {
        wrong.push(format!("{what}: {} and {stored:?}", r.brief()));
    }
}

async fn held_changes(cfg: Cfg, commands: &[&str]) {
    let cfg = Cfg { js: true, ..cfg };
    let Some(mut all) = local(cfg) else { return };
    all.extend(isolated(cfg));
    let Some(all) = with_probe(all).await else { return };
    let mut wrong = Vec::new();
    for w in &all {
        for route in ["tool/%7Bid%7D:slow", "board/%7Bid%7D:slow"] {
            script(w, "ops", &format!("{}/{route}", w.tag), "", HELD_CHANGE).await;
        }
        w.folder("board", board(), &mut wrong).await;
        for command in commands {
            held_change(w, command, false, &mut wrong).await;
            held_change(w, command, true, &mut wrong).await;
        }
    }
    verdict(wrong);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_authors_held_write_is_refused_once_the_object_is_anothers() {
    held_changes(STORES, &["set", "remove", "delete"]).await;
}

/// The writes to another object wait for the commit under `atomic-invocation` alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_authors_held_write_is_refused_once_the_object_is_anothers_atomic() {
    let cfg = Cfg { all_stores: true, ..ATOMIC };
    held_changes(cfg, &["set", "remove", "delete", "setat", "updateat", "removeat", "deleteat"]).await;
}

/// Under `strict`, `creator` is a right over the object's data: none to bind, change or remove a verb on it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn creator_gives_no_right_over_a_verb() {
    let Some(mut all) = local(STORES) else { return };
    let mut wrong = Vec::new();
    for w in &mut all {
        let folder = w.folder("board", board(), &mut wrong).await;
        let post = |n: &str| format!("{folder}/{n}");
        for (name, owner) in [("bare", "mia"), ("mods", "mo"), ("hers", "mia"), ("theirs", "mia"), ("fresh", "mia")] {
            w.plant(&post(name), Some(owner), None, &[("k", "old")]);
        }
        let deploy = |who: &'static str, path: String| {
            let uri = format!("/act/modules?verb={path}:v&kind=action");
            let wasm = crate::tests::link_at_deploy_tests::verb_component("");
            w.send(who, "POST", uri, "application/wasm", wasm)
        };
        let meta = |path: String| w.send("ops", "GET", format!("/act/{path}:v/meta"), "", Vec::new());
        // Verbs bound before the host is `strict`: her own on one post, a moderator's on another.
        for (who, name) in [("mia", "hers"), ("mo", "theirs")] {
            let r = deploy(who, post(name)).await;
            assert!(r.status.is_success(), "[{}] control: deploy on {name}: {}", w.name, r.brief());
        }
        let before = (meta(post("hers")).await.text, meta(post("theirs")).await.text);
        Arc::get_mut(&mut w.st).expect("state").object_binding = ObjectBinding::Strict;
        let deploy = |who: &'static str, path: String| {
            let uri = format!("/act/modules?verb={path}:v&kind=action");
            let wasm = crate::tests::link_at_deploy_tests::verb_component("");
            w.send(who, "POST", uri, "application/wasm", wasm)
        };
        let meta = |path: String| w.send("ops", "GET", format!("/act/{path}:v/meta"), "", Vec::new());

        // She may write the post's data.
        Act::Probe(Change::Write(Site::Put)).expect(w, "mia", &post("fresh"), true, &mut wrong).await;
        let r = deploy("mia", post("fresh")).await;
        if r.status != StatusCode::FORBIDDEN || meta(post("fresh")).await.status != StatusCode::NOT_FOUND {
            wrong.push(format!("[{}] mia binds a verb to her post: {}", w.name, r.brief()));
        }
        let mia = bearer("mia").expect("token");
        for (label, r) in mutate_every_way(&w.st, &post("hers"), &mia).await {
            if r.status != StatusCode::FORBIDDEN {
                wrong.push(format!("[{}] mia, {label} on her own verb: {} {}", w.name, r.status, r.text));
            }
        }
        for name in ["hers", "theirs"] {
            let held = w.stored(&post(name));
            let r = w.send("mia", "DELETE", format!("/act/{}", post(name)), "", Vec::new()).await;
            if r.status != StatusCode::FORBIDDEN || w.stored(&post(name)) != held {
                wrong.push(format!("[{}] mia deletes the post with a verb, {name}: {}", w.name, r.brief()));
            }
        }
        if (meta(post("hers")).await.text, meta(post("theirs")).await.text) != before {
            wrong.push(format!("[{}] a verb changed", w.name));
        }
        // The controls: without a verb she deletes her post, and a moderator manages the verbs of a post of its own.
        Act::Probe(Change::Delete).expect(w, "mia", &post("bare"), true, &mut wrong).await;
        let r = deploy("mo", post("mods")).await;
        assert!(r.status.is_success(), "[{}] control: mo binds: {}", w.name, r.brief());
        let mo = bearer("mo").expect("token");
        for (label, r) in mutate_every_way(&w.st, &post("mods"), &mo).await {
            if !r.status.is_success() {
                wrong.push(format!("[{}] control: mo, {label}: {} {}", w.name, r.status, r.text));
            }
        }
        let r = deploy("mo", post("mods")).await;
        assert!(r.status.is_success(), "[{}] control: mo binds again: {}", w.name, r.brief());
        let r = w.send("mo", "DELETE", format!("/act/{}", post("mods")), "", Vec::new()).await;
        if !r.status.is_success() || !w.stored(&post("mods")).is_empty() {
            wrong.push(format!("[{}] control: mo deletes its post with its verb: {}", w.name, r.brief()));
        }
    }
    verdict(wrong);
}

/// A creator sets no `$policy`, so cannot shut out whoever moderates.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_creator_sets_no_policy() {
    let Some(all) = local(STORES) else { return };
    let mut wrong = Vec::new();
    for w in &all {
        let folder = w.folder("board", board(), &mut wrong).await;
        let closed = json!({ "read": ["owner"], "write": ["owner"], "delete": ["owner"] });
        let refused = |label: &str, r: Out, unchanged: bool, wrong: &mut Vec<String>| {
            if r.status != StatusCode::FORBIDDEN || !unchanged {
                wrong.push(format!("[{}] {label}: {}, unchanged {unchanged}", w.name, r.brief()));
            }
        };
        let new = format!("{folder}/new");
        let r = w.put("mia", &new, &json!({ "k": "v", "$policy": closed })).await;
        refused("in the creating write", r, w.stored(&new).is_empty(), &mut wrong);
        let r = w.put("mia", &new, &json!({ "k": "v" })).await;
        if !r.status.is_success() {
            wrong.push(format!("[{}] control: mia creates without a $policy: {}", w.name, r.brief()));
        }
        let own = format!("{folder}/own");
        w.plant(&own, Some("mia"), None, &[("k", "old")]);
        for body in [json!({ "$policy": closed }), json!({ "k": "new", "$policy": closed })] {
            let before = w.stored(&own);
            let r = w.put("mia", &own, &body).await;
            refused("in a later write", r, w.stored(&own) == before, &mut wrong);
        }
        Act::Probe(Change::Write(Site::Put)).expect(w, "mia", &own, true, &mut wrong).await;
        let r = w.put("ops", &own, &json!({ "$policy": closed })).await;
        if !r.status.is_success() || !w.stored(&own).contains_key("$policy") {
            wrong.push(format!("[{}] control: the folder's owner sets a $policy: {}", w.name, r.brief()));
        }
    }
    verdict(wrong);
}

/// Sets `k` at each path of `paths`, one after the other, whatever the others answer.
fn sets(paths: &[String]) -> String {
    let each: String =
        paths.iter().map(|p| format!("try {{ obj.setAt('{p}', 'k', 'lent'); }} catch (e) {{}}\n")).collect();
    format!("function invoke(i) {{\n{each}return 'ok';\n}}")
}

/// The folders a lent frame writes below, and what it must have left there. `mia` is a member by her role, and the
/// second folder names her.
struct Lent {
    by_role: String,
    by_name: String,
    own: String,
    others: String,
}

impl Lent {
    fn under(w: &World, prefix: &str) -> Lent {
        let folder = w.path("board");
        Lent {
            by_role: format!("{folder}/{prefix}-new"),
            by_name: format!("{folder}/named/{prefix}-new"),
            own: format!("{folder}/{prefix}-own"),
            others: format!("{folder}/{prefix}-others"),
        }
    }

    fn paths(&self) -> [String; 4] {
        [self.by_role.clone(), self.by_name.clone(), self.own.clone(), self.others.clone()]
    }

    async fn setup(w: &World, wrong: &mut Vec<String>) {
        w.folder("board", board(), wrong).await;
        let mut named = board();
        named["create"] = json!(["sub:mia"]);
        w.folder("board/named", named, wrong).await;
    }

    fn plant(&self, w: &World) {
        w.plant(&self.own, Some("mia"), None, &[("k", "old")]);
        w.plant(&self.others, Some("max"), None, &[("k", "old")]);
    }

    fn check(&self, w: &World, frame: &str, wrong: &mut Vec<String>) {
        let member = |path: &str, name: &str| w.stored(path).get(name).cloned();
        let rows = [
            ("a role: entry of create", &self.by_role, "k", None),
            ("the owner of a creation", &self.by_name, "$owner", Some(json!("mia"))),
            ("its own object", &self.own, "k", Some(json!("lent"))),
            ("another's object", &self.others, "k", Some(json!("old"))),
        ];
        for (label, path, name, want) in rows {
            let got = member(path, name);
            if got != want {
                wrong.push(format!("[{}] {frame}, {label}: want {want:?}, got {got:?}", w.name));
            }
        }
    }
}

async fn runs_as_owner(place: Place) {
    let Some(all) = at(Cfg { js: true, ..PLAIN }, place).await else { return };
    let mut wrong = Vec::new();
    for w in &all {
        let lent = Lent::under(w, "as");
        let mias = format!("{}-mia/1:as", w.tag);
        let mos = format!("{}-mo/1:as", w.tag);
        script(w, "mia", &mias, "&runs_as=owner", &sets(&lent.paths())).await;
        script(w, "mo", &mos, "&runs_as=owner", &sets(std::slice::from_ref(&lent.others))).await;
        Lent::setup(w, &mut wrong).await;
        lent.plant(w);
        // Neither the caller's roles nor the owner's reach the frame.
        for verb in [&mias, &mos] {
            let r = w.send("ops+", "POST", format!("/act/{verb}"), "text/plain", b"x".to_vec()).await;
            assert!(r.status.is_success(), "[{}] control: {verb} runs: {}", w.name, r.brief());
        }
        lent.check(w, "runs_as=owner", &mut wrong);
        // The control: with its own token the moderator changes the object.
        Act::Probe(Change::Write(Site::Put)).expect(w, "mo", &lent.others, true, &mut wrong).await;
    }
    verdict(wrong);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_runs_as_owner_frame_is_its_owner_and_holds_no_role() {
    runs_as_owner(Place::Stores).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_runs_as_owner_frame_is_its_owner_and_holds_no_role_in_workers() {
    runs_as_owner(Place::Workers).await;
}

async fn hook_and_schedule(place: Place) {
    let Some(all) = at(Cfg { js: true, ..PLAIN }, place).await else { return };
    let mut wrong = Vec::new();
    for w in &all {
        let (hooked, ticked) = (Lent::under(w, "hook"), Lent::under(w, "tick"));
        let (hook_mark, tick_mark) = (w.path("hook-mark"), w.path("tick-mark"));
        let source = |lent: &Lent, mark: &String| {
            let mut paths = vec![mark.clone()];
            paths.extend(lent.paths());
            sets(&paths)
        };
        let inbox = format!("{}-inbox", w.tag);
        script(w, "mia", &format!("{inbox}/%7Bid%7D:onCreate"), "", &source(&hooked, &hook_mark)).await;
        let tick = format!("{}-tick/1:run", w.tag);
        script(w, "mia", &tick, "", &source(&ticked, &tick_mark)).await;
        Lent::setup(w, &mut wrong).await;
        for (lent, mark) in [(&hooked, &hook_mark), (&ticked, &tick_mark)] {
            lent.plant(w);
            w.plant(mark, Some("mia"), None, &[]);
        }

        let seen = w.put("ops", &format!("{inbox}/x"), &json!({ "$policy": { "read": ["public"] } })).await;
        assert!(seen.status.is_success(), "[{}] control: the hooked creation: {}", w.name, seen.brief());
        let body = json!({ "target": tick, "intervalSeconds": 10 });
        let r = w.send("mia", "POST", "/act/schedules".into(), "application/json", body.to_string().into_bytes()).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] control: the schedule: {}", w.name, r.brief());
        let later = crate::store::now_unix() + 100_000;
        crate::registrations::fire_due_schedules(&w.st, later).await;
        w.st.regs.firings_idle().await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while !w.stored(&hook_mark).contains_key("k") && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        for (frame, lent, mark) in [("a hook", &hooked, &hook_mark), ("a schedule", &ticked, &tick_mark)] {
            assert_eq!(w.stored(mark).get("k"), Some(&json!("lent")), "[{}] control: {frame} ran", w.name);
            lent.check(w, frame, &mut wrong);
        }
    }
    verdict(wrong);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hook_and_a_schedule_are_their_owner_and_hold_no_role() {
    hook_and_schedule(Place::Stores).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hook_and_a_schedule_are_their_owner_and_hold_no_role_in_workers() {
    hook_and_schedule(Place::Workers).await;
}

/// A delegated token of `who`, through a real grant and exchange.
async fn delegated(w: &World, who: &str, read_only: bool) -> String {
    let actor = uniq("actor");
    let subject = bearer(who).expect("token");
    let grant = create(&w.st, &subject, &actor, json!({ "read_only": read_only })).await;
    let id = grant["id"].as_str().expect("grant id");
    let r = ok(xchg(&w.st, id, &token(&actor), ACCESS_TYPE).await);
    r.json["access_token"].as_str().expect("access_token").to_string()
}

async fn delegation_and_write_scope(place: Place) {
    let Some(all) = at(PLAIN, place).await else { return };
    let mut wrong = Vec::new();
    for w in &all {
        let folder = w.folder("board", board(), &mut wrong).await;
        let (writes, reads) = (delegated(w, "mia", false).await, delegated(w, "mia", true).await);
        let mine = format!("{folder}/mine");
        let theirs = format!("{folder}/theirs");
        w.plant(&mine, Some("mia"), None, &[("k", "old")]);
        w.plant(&theirs, Some("max"), None, &[("k", "old")]);
        let put = |path: &str, token: Option<String>, scope: Option<&str>| {
            let fields: Vec<(&'static str, String)> =
                scope.map(|s| ("restact-write-scope", s.to_string())).into_iter().collect();
            let (st, uri) = (w.st.clone(), format!("/act/{path}"));
            async move {
                let body = json!({ "k": "new" }).to_string().into_bytes();
                send_as(st, "PUT", uri, token, &fields, "application/json", body).await
            }
        };
        let mia = bearer("mia");
        let (own_scope, other_scope) = (format!("\"{mine}\""), format!("\"{theirs}\""));
        let refused = [
            ("a read-only grant", &mine, Some(reads.clone()), None),
            ("a grant at another's object", &theirs, Some(writes.clone()), None),
            ("the scope none", &mine, mia.clone(), Some("none")),
            ("a scope elsewhere", &mine, mia.clone(), Some(other_scope.as_str())),
        ];
        for (label, path, token, scope) in refused {
            let before = w.stored(path);
            let r = put(path, token, scope).await;
            if r.status != StatusCode::FORBIDDEN || w.stored(path) != before {
                wrong.push(format!("[{}] {label}: {}", w.name, r.brief()));
            }
        }
        // The same through a verb.
        let before = w.stored(&mine);
        let command = format!("setat {mine} k new").into_bytes();
        let uri = format!("/act/{}:run", w.path("tool/x"));
        let fields = [("restact-write-scope", "none".to_string())];
        let r = send_as(w.st.clone(), "POST", uri, mia.clone(), &fields, "text/plain", command).await;
        if r.status != StatusCode::FORBIDDEN || w.stored(&mine) != before {
            wrong.push(format!("[{}] a verb under the scope none: {}", w.name, r.brief()));
        }
        for (label, token, scope) in [
            ("a write grant at its own object", Some(writes.clone()), None),
            ("a scope that names the object", mia.clone(), Some(own_scope.as_str())),
        ] {
            w.plant(&mine, Some("mia"), None, &[("k", "old")]);
            let r = put(&mine, token, scope).await;
            if !r.status.is_success() || w.stored(&mine).get("k") != Some(&json!("new")) {
                wrong.push(format!("[{}] {label}: {}", w.name, r.brief()));
            }
        }
        // A creation through the grant is the creation of the person.
        let new = format!("{folder}/by-grant");
        let r = put(&new, Some(reads), None).await;
        if r.status.is_success() || !w.stored(&new).is_empty() {
            wrong.push(format!("[{}] a read-only grant creates: {}", w.name, r.brief()));
        }
        let r = put(&new, Some(writes.clone()), None).await;
        if !r.status.is_success() || w.stored(&new).get("$owner") != Some(&json!("mia")) {
            wrong.push(format!("[{}] a write grant creates as mia: {}", w.name, r.brief()));
        }
        w.plant(&mine, Some("mia"), None, &[("k", "old")]);
        let r = send_as(w.st.clone(), "DELETE", format!("/act/{mine}"), Some(writes), &[], "", Vec::new()).await;
        if !r.status.is_success() || !w.stored(&mine).is_empty() {
            wrong.push(format!("[{}] a write grant deletes its own object: {}", w.name, r.brief()));
        }
    }
    verdict(wrong);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_grant_and_a_write_scope_bound_what_a_creator_may_do() {
    delegation_and_write_scope(Place::Stores).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_grant_and_a_write_scope_bound_what_a_creator_may_do_in_workers() {
    delegation_and_write_scope(Place::Workers).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_policy_and_access_read_backs_count_creator() {
    let Some(all) = local(STORES) else { return };
    let mut wrong = Vec::new();
    for w in &all {
        let folder = w.folder("board", board(), &mut wrong).await;
        let post = format!("{folder}/post");
        w.plant(&post, Some("mia"), None, &[("k", "old")]);
        let get = move |who: &'static str, uri: String| async move {
            let r = w.send(who, "GET", uri, "", Vec::new()).await;
            let body = serde_json::from_str::<Value>(&r.text).unwrap_or(Value::Null);
            (r.status, body)
        };
        let words = json!(["owner", "role:moderator", "creator"]);
        for (label, uri) in [
            ("the folder", format!("/act/{folder}?meta=policy")),
            ("the folder, raw", format!("/act/{folder}?meta=policy&raw=1")),
            ("a post", format!("/act/{post}?meta=policy")),
        ] {
            let (status, body) = get("ops", uri).await;
            let right = status == StatusCode::OK
                && body["write"] == words
                && body["delete"] == words
                && body["create"] == json!(["role:member"]);
            if !right {
                wrong.push(format!("[{}] ?meta=policy of {label}: {status} {body}", w.name));
            }
        }
        for (who, path, bits) in [
            ("mia", &post, [true, true, true, false]),
            ("max", &post, [true, false, false, false]),
            ("mo", &post, [true, true, true, false]),
            ("ops", &post, [true, true, true, true]),
            ("mia", &folder, [true, false, false, false]),
        ] {
            let (status, body) = get(who, format!("/act/{path}?meta=access")).await;
            let want = json!({ "read": bits[0], "write": bits[1], "delete": bits[2], "manage": bits[3] });
            let got = ["read", "write", "delete", "manage"].map(|k| body[k] == want[k]);
            if status != StatusCode::OK || got.contains(&false) {
                let on = if path == &post { "the post" } else { "the folder" };
                wrong.push(format!("[{}] {who} ?meta=access of {on}: want {want}, got {status} {body}", w.name));
            }
        }
    }
    verdict(wrong);
}

#[tokio::test]
async fn creator_matcher_is_advertised_with_folder_rules_alone() {
    let mut wrong = Vec::new();
    for inherit in [true, false] {
        for w in local(Cfg { inherit, ..PLAIN }).expect("no artifact is needed") {
            let doc = crate::discovery::service_config_json(&w.st);
            let features = doc["features"].as_array().expect("features");
            if features.iter().any(|f| f == "creator-matcher") != inherit {
                wrong.push(format!("folder rules {inherit}: {features:?}"));
            }
        }
    }
    verdict(wrong);
}
