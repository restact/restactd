//! Secrets at `/secrets/<name>` (ADR-0087), what a black-box check cannot reach: a backend or a store that fails part way,
//! writes that meet, the versions the backend keeps, and where a planted value may not appear. The conformance suite has
//! the requests and answers.
//!
//! The backend lives in the server process alone, so the in-process executor covers both executor modes here.
//!
//! One filter selects the file: cargo test -p restactd --lib secrets_tests.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::policy::Subject;
use crate::secret_lookup::{Refused, SecretParts, SecretRequest, SecretUse};
use crate::store::{Attrs, AttrsExt, MemStore};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, backends_own_db, uniq};
use crate::tests::secrets_rig::*;
use crate::tests::test_support::declare_members;
use crate::wasm_exec::secret_records::record_key;

const NAME: &str = "ws/stripe";

fn get(name: &str) -> Req {
    Req::new("GET", &format!("/secrets/{name}")).by("alice")
}

fn delete(name: &str) -> Req {
    Req::new("DELETE", &format!("/secrets/{name}")).by("alice")
}

async fn stored(r: &Rig, name: &str, value: &str) -> R {
    let res = send(r, secret_req(name, json!({ "value": value }))).await;
    assert!(res.status.is_success(), "store {name}: {}", res.status);
    res
}

/// The value a connector at `connector` gets of `name` when `caller` uses it.
fn used(r: &Rig, name: &str, caller: &str, connector: &str) -> Result<Vec<u8>, Refused> {
    let parts = SecretParts { embedder: None, backend: Some(r.vault.clone()) };
    let read = |name: &str, principal: &crate::auth::Principal| r.exec.secrets().secret_for_use(name, principal);
    let principal = who(caller);
    let request = SecretRequest { name, principal: &principal, usage: SecretUse::Connector { path: connector } };
    let source = parts.source(&read);
    let granted = source.check(&request)?;
    source.value(&request, &granted).map(|value| value.expose_bytes().to_vec())
}

/// The backend holds exactly the value the record names.
fn assert_agree(r: &Rig, name: &str, what: &str) {
    let named = record(r, name);
    let named: Vec<String> = named.str_of("version").map(String::from).into_iter().collect();
    assert_eq!(r.vault.versions(name), named, "{what}: the backend and the record differ");
}

/// Runs `first` until the backend call the hook holds, then `second` for a fixed window, then lets `first` go on.
fn while_held(r: &Arc<Rig>, op: &'static str, first: Req, second: Req) -> ((StatusCode, String), (StatusCode, String)) {
    let (reached, at_gate) = mpsc::channel();
    let (open, gate) = mpsc::channel::<()>();
    let (reached, gate) = (Mutex::new(Some(reached)), Mutex::new(gate));
    r.vault.on(move |called, _, _| {
        // Only the first such call is held.
        if called == op {
            if let Some(reached) = reached.lock().unwrap().take() {
                reached.send(()).unwrap();
                let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(30));
            }
        }
        Act::Go
    });
    let run = |r: Arc<Rig>, q: Req| {
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
            let res = rt.block_on(send(&r, q));
            (res.status, res.text)
        })
    };
    let a = run(r.clone(), first);
    at_gate.recv_timeout(Duration::from_secs(20)).expect("the first request reaches the backend");
    let b = run(r.clone(), second);
    std::thread::sleep(Duration::from_millis(300));
    assert!(!b.is_finished(), "the second request did not wait for the first");
    open.send(()).unwrap();
    let out = (a.join().unwrap(), b.join().unwrap());
    r.vault.heal();
    out
}

// ---- the life of a secret -------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_secret_is_created_rotated_and_deleted_on_every_store() {
    for b in backends() {
        let tag = uniq("sec-life");
        let _scratch = b.scratch(&tag);
        let name = format!("{tag}/key");
        let r = rig_with(Opts { store: Some(b.store.clone()), ..Opts::default() }, |_| {});
        let made = stored(&r, &name, "one").await;
        assert_eq!(made.status, StatusCode::CREATED, "{}", b.name);
        let first = version(&r, &name);
        assert_eq!(made.json, json!({"version": first, "connectors": [], "verifiers": []}), "{}", b.name);
        let turned = stored(&r, &name, "two").await;
        assert_eq!(turned.status, StatusCode::OK, "{}", b.name);
        let second = version(&r, &name);
        assert_ne!(first, second, "{}", b.name);
        assert_ne!(made.header("etag"), turned.header("etag"), "{}", b.name);
        assert_eq!(r.vault.value(&name, &second), Some(b"two".to_vec()), "{}", b.name);
        assert_agree(&r, &name, b.name);
        assert_eq!(send(&r, delete(&name)).await.status, StatusCode::NO_CONTENT, "{}", b.name);
        assert!(r.vault.versions(&name).is_empty() && record(&r, &name).is_empty(), "{}", b.name);
        assert_eq!(send(&r, get(&name)).await.status, StatusCode::NOT_FOUND, "{}", b.name);
        // Something for the scratch to find.
        stored(&r, &name, "three").await;
    }
}

/// The tag covers `$owner` and `$policy`, which a reader is not shown. It is keyed (ADR-0148), so a reader cannot
/// confirm a guess at them.
#[tokio::test(flavor = "multi_thread")]
async fn the_tag_of_a_secret_is_not_a_plain_hash() {
    use crate::canonical_json::canonical_json_map;
    let r = rig();
    let policy = json!({"read": ["owner", "sub:bob"], "write": ["owner"], "delete": ["owner"]});
    stored(&r, NAME, CANARY).await;
    let shared = send(&r, secret_req(NAME, json!({"$policy": policy}))).await;
    assert_eq!(shared.status, StatusCode::OK);
    let seen = send(&r, get(NAME).by("bob")).await;
    assert_eq!(seen.status, StatusCode::OK);
    let tag = seen.header("etag");
    assert_eq!(tag.len(), 66, "quoted, 64 hex digits: {tag}");

    let shown: Attrs = serde_json::from_str(&seen.text).expect("the members");
    assert!(!shown.contains_key("$owner") && !shown.contains_key("$policy"));
    let held = record(&r, NAME);
    let (owner, text) = (held["$owner"].clone(), held["$policy"].clone());
    for owner in [None, Some(owner)] {
        for policy in [None, Some(text.clone()), Some(policy.clone())] {
            let mut guess = shown.clone();
            guess.extend(owner.clone().map(|o| ("$owner".to_string(), o)));
            guess.extend(policy.map(|p| ("$policy".to_string(), p)));
            let members = canonical_json_map(&guess);
            // Alone, and bound to the path as the keyed tag is.
            let path = record_key(NAME);
            let bound = [&(path.len() as u32).to_be_bytes()[..], path.as_bytes(), &members[..]].concat();
            for (what, bytes) in [("members", &members), ("path and members", &bound)] {
                let plain = crate::store::sha256_hex(bytes);
                assert_ne!(tag.trim_matches('"'), plain, "a plain hash of the {what}: {:?}", guess.keys());
            }
        }
    }
}

/// B1: an anchor made above a secret after it gives the anchor's owner nothing of the secret.
#[tokio::test(flavor = "multi_thread")]
async fn a_later_anchor_above_a_secret_gives_its_owner_nothing() {
    for b in backends() {
        let tag = uniq("sec-anchor");
        let _scratch = b.scratch(&tag);
        let (above, name) = (format!("{tag}/team"), format!("{tag}/team/keys/stripe"));
        let r = rig_with(Opts { store: Some(b.store.clone()), governed: true, ..Opts::default() }, |_| {});
        let lists = json!({"value": CANARY, "connectors": [format!("{tag}/conn")]});
        assert_eq!(send(&r, secret_req(&name, lists)).await.status, StatusCode::CREATED);
        // Stored as another principal's, whatever the ancestor guard would answer to the request.
        let mut anchor = Attrs::new();
        anchor.insert("$owner".into(), "mallory".into());
        let all = json!({"inherit": true, "read": ["owner"], "write": ["owner"], "delete": ["owner"]});
        anchor.insert("$policy".into(), all.to_string().into());
        r.store.put_attrs(&above, &anchor).unwrap();
        let before = record(&r, &name);

        let as_mallory = |mut q: Req| {
            q.token = Some(crate::tests::grants_tests::token("mallory"));
            q
        };
        let mut read_policy = get(&name);
        read_policy.query = "?meta=policy";
        let res = send(&r, as_mallory(read_policy)).await;
        assert_eq!(res.status, StatusCode::NOT_FOUND, "{} ?meta=policy", b.name);
        let open = json!({"$policy": {"read": ["sub:mallory"], "write": ["sub:mallory"], "delete": ["owner"]}});
        let bind = json!({"connectors": ["mallory/conn"]});
        for (what, body) in [("$policy", open), ("connectors", bind), ("value", json!({"value": "x"}))] {
            let res = send(&r, as_mallory(secret_req(&name, body))).await;
            assert!(res.status.is_client_error(), "{} {what}: {}", b.name, res.status);
            assert!(!res.text.contains(CANARY));
            assert_eq!(record(&r, &name), before, "{} {what} changed the record", b.name);
        }
        assert!(matches!(used(&r, &name, "mallory", &format!("{tag}/conn")), Err(Refused::Denied)), "{}", b.name);
        // The owner of the secret keeps the last word on its policy.
        let own = json!({"$policy": {"read": ["owner"], "write": ["owner"], "delete": ["owner"]}});
        assert_eq!(send(&r, secret_req(&name, own)).await.status, StatusCode::OK, "{}", b.name);
    }
}

// ---- versions: which value serves -----------------------------------------------------------------

/// B2: a value kept from before a rotation, a delete or a reset serves nobody afterwards, the next owner included.
#[tokio::test(flavor = "multi_thread")]
async fn a_kept_value_serves_neither_a_rotated_a_deleted_nor_the_next_secret_of_the_name() {
    let r = rig();
    // The backend keeps every value, as one that restores a backup does.
    let body = json!({"value": "old", "connectors": ["alice/conn"]});
    send(&r, secret_req(NAME, body)).await;
    let old = version(&r, NAME);
    r.vault.fail("delete");
    stored(&r, NAME, "new").await;
    assert_eq!(r.vault.value(NAME, &old), Some(b"old".to_vec()), "the old value is still held");
    assert_eq!(used(&r, NAME, "alice", "alice/conn").unwrap(), b"new");

    // A reset discards the record and leaves both values; bob takes the name.
    r.store.delete_attrs(&record_key(NAME)).unwrap();
    assert!(matches!(used(&r, NAME, "alice", "alice/conn"), Err(Refused::Denied)));
    let taken = secret_req(NAME, json!({"connectors": ["bob/conn"]})).by("bob");
    assert_eq!(send(&r, taken).await.status, StatusCode::CREATED);
    assert!(matches!(used(&r, NAME, "bob", "bob/conn"), Err(Refused::NoValue)), "bob gets no value of alice's");
    store_secret(&r.exec, "bob", NAME, "bobs", &[]).unwrap();
    assert_eq!(used(&r, NAME, "bob", "bob/conn").unwrap(), b"bobs");
}

/// A record without a `version` never resolves, even where the backend holds a value under some version of the name.
#[test]
fn a_record_without_a_version_never_resolves() {
    let r = rig();
    store_secret(&r.exec, "alice", NAME, "v", &["alice/conn"]).unwrap();
    let mut record = record(&r, NAME);
    record.remove("version");
    r.store.put_attrs(&record_key(NAME), &record).unwrap();
    let resolves = r.vault.calls("resolve");
    assert!(matches!(used(&r, NAME, "alice", "alice/conn"), Err(Refused::NoValue)));
    assert_eq!(r.vault.calls("resolve"), resolves, "the backend is not even asked");
}

#[test]
fn a_connector_gets_only_a_secret_that_lists_it() {
    let r = rig();
    store_secret(&r.exec, "alice", NAME, "v", &["alice/conn"]).unwrap();
    assert_eq!(used(&r, NAME, "alice", "alice/conn").unwrap(), b"v");
    for other in ["alice/other", "alice/conn/x", "alice"] {
        assert!(matches!(used(&r, NAME, "alice", other), Err(Refused::NotBound(_))), "{other}");
    }
    assert!(matches!(used(&r, NAME, "bob", "alice/conn"), Err(Refused::Denied)));
    assert!(matches!(used(&r, "ws/absent", "bob", "alice/conn"), Err(Refused::Denied)), "absent looks the same");
}

#[tokio::test]
async fn a_connectors_entry_that_names_a_verb_is_refused() {
    let r = rig();
    for entry in ["a/b:c", "a:c", "/a/b:c", "a/b:", ":c"] {
        let res = send(&r, secret_req(NAME, json!({"value": CANARY, "connectors": ["ok/conn", entry]}))).await;
        assert_eq!((res.status, res.code()), (StatusCode::BAD_REQUEST, "invalid-input"), "{entry}");
        assert!(!res.text.contains(CANARY) && !res.text.contains(entry), "{entry}");
    }
    assert!(record(&r, NAME).is_empty() && r.vault.calls("put") == 0, "nothing is stored");
}

/// A caller who may not read a secret meets the answers of a name nobody uses, whatever the method.
#[tokio::test]
async fn a_secret_the_caller_may_not_read_answers_as_an_absent_one() {
    let r = rig();
    stored(&r, NAME, CANARY).await;
    let absent = "ws/absent";
    for (method, query) in [("GET", ""), ("GET", "?meta=policy"), ("GET", "?meta=access"), ("HEAD", ""), ("DELETE", "")]
    {
        let ask = |name: &str| Req { query, ..Req::new(method, &format!("/secrets/{name}")).by("bob") };
        let (there, not) = (send(&r, ask(NAME)).await, send(&r, ask(absent)).await);
        let said = |x: &R, name: &str| (x.status, x.text.replace(name, "<name>"), x.header("etag").to_string());
        assert_eq!(said(&there, NAME), said(&not, absent), "{method} {query}");
        assert!(there.status == StatusCode::NOT_FOUND, "{method} {query}: {}", there.status);
    }
    assert!(!send(&r, Req::new("GET", "/secrets").by("bob")).await.text.contains("stripe"));
    assert_eq!(r.vault.versions(NAME).len(), 1, "nothing was removed");
}

/// `null` is no value of any member, and a refused request stores nothing.
#[tokio::test]
async fn a_null_member_is_refused() {
    let r = rig();
    for member in ["value", "connectors", "verifiers", "$policy", "$owner"] {
        let mut body = json!({"value": CANARY});
        body[member] = Value::Null;
        let res = send(&r, secret_req(NAME, body)).await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{member}");
        assert!(!res.text.contains(CANARY), "{member}");
    }
    assert!(record(&r, NAME).is_empty() && r.vault.calls("put") == 0, "nothing is stored");
}

/// A reset takes every value its records name, an earlier one a rotation left included, and one it cannot remove
/// serves nobody after it.
#[tokio::test(flavor = "multi_thread")]
async fn a_reset_takes_the_values_with_the_records() {
    // It wipes the store, so not the PostgreSQL database that other tests share.
    let stores = backends_own_db().await;
    for (b, fails) in stores.iter().flat_map(|b| [(b, false), (b, true)]) {
        let r = rig_with(Opts { store: Some(b.store.clone()), ..Opts::default() }, |_| {});
        r.vault.fail("delete");
        stored(&r, NAME, "one").await;
        stored(&r, NAME, "two").await;
        stored(&r, "bob/key", "three").await;
        assert_eq!(r.vault.versions(NAME).len(), 2, "setup: the rotation left the earlier value");
        let left = version(&r, NAME);
        if !fails {
            r.vault.heal();
        }
        r.exec.reset().expect("reset");
        assert!(record(&r, NAME).is_empty() && record(&r, "bob/key").is_empty(), "{}: a record is left", b.name);
        assert_eq!(send(&r, get(NAME)).await.status, StatusCode::NOT_FOUND, "{}", b.name);
        assert_eq!(
            (r.vault.versions(NAME).len(), r.vault.versions("bob/key").len()),
            if fails { (2, 1) } else { (0, 0) },
            "{}",
            b.name
        );
        r.vault.heal();
        stored(&r, NAME, "four").await;
        assert_ne!(version(&r, NAME), left);
        assert_eq!(r.vault.value(NAME, &version(&r, NAME)), Some(b"four".to_vec()));
    }
}

// ---- a backend or a store that fails part way -----------------------------------------------------

#[tokio::test]
async fn a_put_the_backend_refuses_leaves_the_secret_as_it_was() {
    for act in [Act::Fail, Act::FailAfter] {
        let r = rig();
        let created = secret_req(NAME, json!({"value": CANARY}));
        r.vault.on(move |op, _, _| if op == "put" { act } else { Act::Go });
        let res = send(&r, created.clone()).await;
        assert_eq!((res.status, res.code()), (StatusCode::SERVICE_UNAVAILABLE, "unavailable"));
        assert!(!res.text.contains(CANARY));
        assert!(record(&r, NAME).is_empty() && r.vault.versions(NAME).is_empty(), "no half-made secret");

        r.vault.heal();
        stored(&r, NAME, "one").await;
        let before = record(&r, NAME);
        r.vault.on(move |op, _, _| if op == "put" { act } else { Act::Go });
        assert_eq!(send(&r, created).await.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(record(&r, NAME), before);
        assert_agree(&r, NAME, "a failed rotation");
    }
}

/// T1 and H1: a value a rotation could not remove is remembered and goes with a later write or the `DELETE`.
#[tokio::test]
async fn an_earlier_value_a_rotation_left_is_removed_later() {
    for by_rotation in [true, false] {
        let r = rig();
        stored(&r, NAME, "one").await;
        r.vault.fail("delete");
        for value in ["two", "three"] {
            assert_eq!(stored(&r, NAME, value).await.status, StatusCode::OK, "the rotation itself succeeded");
        }
        assert_eq!(r.vault.versions(NAME).len(), 3, "both removals failed");
        let shown = send(&r, get(NAME)).await;
        assert_eq!(shown.json, json!({"version": version(&r, NAME), "connectors": [], "verifiers": []}));
        r.vault.heal();
        if by_rotation {
            stored(&r, NAME, "four").await;
            assert_agree(&r, NAME, "after the next rotation");
        } else {
            assert_eq!(send(&r, delete(NAME)).await.status, StatusCode::NO_CONTENT);
            assert!(r.vault.versions(NAME).is_empty(), "no older value outlives the DELETE");
        }
    }
}

/// H2: a record write whose answer was lost may have landed, and then its value stays.
#[tokio::test]
async fn a_record_write_that_landed_keeps_its_value_and_one_that_did_not_leaves_none() {
    let store = FaultStore::new(Arc::new(MemStore::new()));
    let r = rig_with(Opts { store: Some(store.clone()), ..Opts::default() }, |_| {});
    let key = record_key(NAME);
    send(&r, secret_req(NAME, json!({"value": "one", "connectors": ["alice/conn"]}))).await;

    store.lose_next_put_attrs(&key);
    let res = send(&r, secret_req(NAME, json!({"value": "two"}))).await;
    assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(store.injected(), 1);
    assert_eq!(used(&r, NAME, "alice", "alice/conn").unwrap(), b"two", "the landed version resolves");

    stored(&r, NAME, "three").await;
    assert_agree(&r, NAME, "after a later write");
}

/// H2: a record write can also land after its error, so its value is kept then too.
#[tokio::test]
async fn a_record_write_that_lands_after_its_error_finds_its_value() {
    let store = FaultStore::new(Arc::new(MemStore::new()));
    let r = rig_with(Opts { store: Some(store.clone()), ..Opts::default() }, |_| {});
    send(&r, secret_req(NAME, json!({"value": "one", "connectors": ["alice/conn"]}))).await;
    store.delay_next_put_attrs(&record_key(NAME));
    let res = send(&r, secret_req(NAME, json!({"value": "two"}))).await;
    assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(used(&r, NAME, "alice", "alice/conn").unwrap(), b"one", "until it lands the secret is as it was");
    assert!(store.land_late_put_attrs());
    assert_eq!(used(&r, NAME, "alice", "alice/conn").unwrap(), b"two");
}

/// Once a later `PUT` or a `DELETE` has succeeded, a write that failed before it does nothing when it lands.
#[tokio::test]
async fn a_late_record_write_never_wins_over_a_newer_one() {
    for creates in [true, false] {
        for deletes in [true, false] {
            let what = format!("creates {creates}, deletes {deletes}");
            let store = FaultStore::new(Arc::new(MemStore::new()));
            let r = rig_with(Opts { store: Some(store.clone()), ..Opts::default() }, |_| {});
            if !creates {
                stored(&r, NAME, "one").await;
            }
            store.delay_next_put_attrs(&record_key(NAME));
            let late = send(&r, secret_req(NAME, json!({"value": "two"}))).await;
            assert_eq!(late.status, StatusCode::SERVICE_UNAVAILABLE, "{what}");
            if !(creates && deletes) {
                stored(&r, NAME, "three").await;
            }
            if deletes && !creates {
                assert_eq!(send(&r, delete(NAME)).await.status, StatusCode::NO_CONTENT, "{what}");
            }
            let before = record(&r, NAME);
            // A creation that nothing followed may still take effect: the answer to it was a `503`.
            assert_eq!(store.land_late_put_attrs(), creates && deletes, "{what}");
            if !(creates && deletes) {
                assert_eq!(record(&r, NAME), before, "{what}");
            }
        }
    }
}

/// The write of a record whose row changed after it was read is not made, and the value it brought is removed.
#[tokio::test]
async fn a_write_that_finds_another_record_than_it_read_stores_nothing() {
    for op in ["put", "delete"] {
        let r = rig();
        stored(&r, NAME, "one").await;
        let mut other = record(&r, NAME);
        other.insert("connectors".into(), json!(["alice/other"]));
        let (store, landed) = (r.store.clone(), other.clone());
        // Another write lands while the backend is asked.
        r.vault.on(move |called, _, _| {
            if called == op {
                store.put_attrs(&record_key(NAME), &landed).unwrap();
            }
            Act::Go
        });
        let request = if op == "put" { secret_req(NAME, json!({"value": "two"})) } else { delete(NAME) };
        let res = send(&r, request).await;
        assert_eq!((res.status, res.code()), (StatusCode::SERVICE_UNAVAILABLE, "unavailable"), "{op}");
        assert_eq!(record(&r, NAME), other, "{op}: the other write stays");
        let kept = r.vault.versions(NAME);
        assert_eq!(kept.len(), usize::from(op == "put"), "{op}: {kept:?}");
    }
}

/// The conditional write and delete of every store.
#[test]
fn a_conditional_write_applies_to_the_row_it_names_alone() {
    for b in backends() {
        let tag = uniq("sec-cond");
        let _scratch = b.scratch(&tag);
        let owner = format!("{tag}-owner");
        let row = |version: &str| Attrs::from([("$owner".into(), json!(owner)), ("version".into(), json!(version))]);
        let (path, none, n) = (record_key(&format!("{tag}/key")), Attrs::new(), b.name);
        assert!(!b.store.put_attrs_if(&path, &row("two"), &row("one")).unwrap(), "{n}: there is no row");
        assert!(b.store.put_attrs_if(&path, &row("one"), &none).unwrap(), "{n}");
        assert!(!b.store.put_attrs_if(&path, &row("two"), &none).unwrap(), "{n}: there is a row");
        assert!(!b.store.put_attrs_if(&path, &row("two"), &row("two")).unwrap(), "{n}: it is another row");
        assert_eq!(b.store.get_attrs(&path).unwrap(), row("one"), "{n}");
        assert!(b.store.put_attrs_if(&path, &row("two"), &row("one")).unwrap(), "{n}");
        assert!(!b.store.delete_attrs_if(&path, &row("one")).unwrap(), "{n}");
        assert_eq!(b.store.get_attrs(&path).unwrap(), row("two"), "{n}");
        assert_eq!(b.store.owner_object_count(&owner).unwrap(), 1, "{n}");
        assert!(b.store.delete_attrs_if(&path, &row("two")).unwrap(), "{n}");
        assert!(b.store.get_attrs(&path).unwrap().is_empty(), "{n}");
        assert_eq!(b.store.owner_object_count(&owner).unwrap(), 0, "{n}");
        assert!(b.store.put_attrs_if(&path, &row("three"), &none).unwrap(), "{n}: the path is free again");
    }
}

/// On PostgreSQL a statement can wait on the server while a newer write commits. It then applies to nothing.
#[cfg(feature = "postgres")]
#[test]
fn a_statement_that_waited_for_a_newer_write_does_nothing() {
    let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|url| !url.is_empty()) else {
        assert!(
            std::env::var_os("RESTACT_TEST_REQUIRE_PG").is_none(),
            "RESTACT_TEST_REQUIRE_PG is set without a database"
        );
        return;
    };
    // One node with several connections: the statement that waits and the one that holds the row do not share one.
    let node = crate::pg::test_support::connect(&url).unwrap();
    let (store, other) = (node.store.clone(), crate::pg::test_support::node_of(&node));
    let row = |version: &str| Attrs::from([("$owner".into(), json!("sec-late")), ("version".into(), json!(version))]);
    for deletes in [false, true] {
        let path = record_key(&uniq("sec-late"));
        store.put_attrs(&path, &row("one")).unwrap();
        let (pool, key, newer) = (other.pool(), path.clone(), json!(row("newer")));
        let held = other
            .block(async move {
                let mut tx = pool.begin().await.map_err(crate::pg::to_io)?;
                sqlx::query("UPDATE object_attrs SET attrs = $2 WHERE object_path = $1")
                    .bind(key)
                    .bind(newer)
                    .execute(&mut *tx)
                    .await
                    .map_err(crate::pg::to_io)?;
                Ok(tx)
            })
            .unwrap();
        let (late, key, read, new) = (store.clone(), path.clone(), row("one"), row("late"));
        let late = std::thread::spawn(move || match deletes {
            true => late.delete_attrs_if(&key, &read),
            false => late.put_attrs_if(&key, &new, &read),
        });
        std::thread::sleep(Duration::from_millis(400));
        assert!(!late.is_finished(), "deletes {deletes}: the statement was to wait for the row");
        other.block(async move { held.commit().await.map_err(crate::pg::to_io) }).unwrap();
        assert!(!late.join().unwrap().unwrap(), "deletes {deletes}");
        assert_eq!(store.get_attrs(&path).unwrap(), row("newer"), "deletes {deletes}");
        store.delete_attrs(&path).unwrap();
    }

    // A creation whose commit is still on its way keeps every later one waiting, so it cannot land after one that
    // succeeded, nor after a `DELETE` of that one.
    let path = record_key(&uniq("sec-late"));
    let (pool, key, early) = (other.pool(), path.clone(), json!(row("early")));
    let held = other
        .block(async move {
            let mut tx = pool.begin().await.map_err(crate::pg::to_io)?;
            sqlx::query("SELECT pg_advisory_xact_lock($2, hashtext($1))")
                .bind(&key)
                .bind(crate::pg::PATH_LOCK_CLASS)
                .execute(&mut *tx)
                .await
                .map_err(crate::pg::to_io)?;
            sqlx::query("INSERT INTO object_attrs (object_path, attrs) VALUES ($1, $2)")
                .bind(&key)
                .bind(early)
                .execute(&mut *tx)
                .await
                .map_err(crate::pg::to_io)?;
            Ok(tx)
        })
        .unwrap();
    let (later, key, new) = (store.clone(), path.clone(), row("later"));
    let later = std::thread::spawn(move || later.put_attrs_if(&key, &new, &Attrs::new()));
    std::thread::sleep(Duration::from_millis(400));
    assert!(!later.is_finished(), "the later creation was to wait for the earlier one");
    other.block(async move { held.commit().await.map_err(crate::pg::to_io) }).unwrap();
    assert!(!later.join().unwrap().unwrap(), "it finds the row of the earlier one");
    assert_eq!(store.get_attrs(&path).unwrap(), row("early"));
    store.delete_attrs(&path).unwrap();
}

/// A refusal by the store is final, so the value it leaves without a record goes at once.
#[tokio::test]
async fn a_record_write_the_store_refuses_leaves_no_value() {
    let store = FaultStore::new(Arc::new(MemStore::new()));
    let r = rig_with(Opts { store: Some(store.clone()), ..Opts::default() }, |_| {});
    for held in [false, true] {
        store.refuse_next_put_attrs(&record_key(NAME));
        let res = send(&r, secret_req(NAME, json!({"value": "two"}))).await;
        assert!(res.status.is_client_error(), "held {held}: {}", res.status);
        assert_agree(&r, NAME, "after a refused record write");
        stored(&r, NAME, "one").await;
    }
}

/// What PostgreSQL says a failed statement did: an `ERROR` undid it, a connection that ended says nothing.
#[cfg(feature = "postgres")]
#[test]
fn only_an_error_the_database_answers_is_a_definite_refusal() {
    let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|url| !url.is_empty()) else {
        assert!(
            std::env::var_os("RESTACT_TEST_REQUIRE_PG").is_none(),
            "RESTACT_TEST_REQUIRE_PG is set without a database"
        );
        return;
    };
    let backend = crate::pg::test_support::backend(&url).unwrap();
    for (statement, definite) in
        [("SELECT 1/0", true), ("SELECT pg_terminate_backend(pg_backend_pid())", false), ("SELECT 1/0", true)]
    {
        let pool = backend.pool();
        let failed = backend
            .block(async move { sqlx::query(statement).execute(&pool).await.map(drop).map_err(crate::pg::to_io) });
        let e = failed.unwrap_err();
        assert_eq!(crate::store::definitely_refused(&e), definite, "{statement}: {e}");
    }
    assert!(!crate::store::definitely_refused(&std::io::Error::from(std::io::ErrorKind::TimedOut)));
}

/// The removals one `PUT` makes under the secret's lock are few, and end at the first that fails.
#[tokio::test]
async fn a_put_tries_few_earlier_values_and_stops_at_the_first_failure() {
    let r = rig();
    r.vault.fail("delete");
    for n in 0..9 {
        let before = r.vault.calls("delete");
        assert!(stored(&r, NAME, "v").await.status.is_success());
        assert_eq!(r.vault.calls("delete") - before, usize::from(n > 0), "rotation {n} went on after a failure");
    }
    assert_eq!(r.vault.versions(NAME).len(), 9, "every value is still there");
    r.vault.heal();
    let before = r.vault.calls("delete");
    stored(&r, NAME, "v").await;
    assert_eq!((r.vault.calls("delete") - before, r.vault.versions(NAME).len()), (4, 6));
    for _ in 0..2 {
        stored(&r, NAME, "v").await;
    }
    assert_agree(&r, NAME, "after enough rotations");
}

/// The largest value is taken and used; one byte more is refused before anything stored is read, alike for every name.
#[tokio::test]
async fn a_value_over_the_limit_is_refused_alike_for_every_name() {
    let r = rig();
    let most = "é".repeat(crate::secrets::MAX_VALUE_BYTES / 2);
    let res = send(&r, secret_req(NAME, json!({"value": most, "connectors": ["alice/conn"]}))).await;
    assert_eq!(res.status, StatusCode::CREATED);
    assert_eq!(used(&r, NAME, "alice", "alice/conn").unwrap(), most.as_bytes());
    let (before, puts) = (record(&r, NAME), r.vault.calls("put"));
    let body = json!({"value": format!("{most}x")});
    let mut said = Vec::new();
    for (name, who) in [(NAME, "alice"), (NAME, "bob"), ("ws/absent", "bob")] {
        let res = send(&r, secret_req(name, body.clone()).by(who).header("if-match", "\"stale\"")).await;
        assert_eq!((res.status, res.code()), (StatusCode::PAYLOAD_TOO_LARGE, "payload-too-large"));
        assert!(!res.text.contains('é'), "the answer quotes the value");
        said.push(res.text);
    }
    assert!(said.iter().all(|text| *text == said[0]), "the answers differ");
    assert_eq!((record(&r, NAME), r.vault.calls("put")), (before, puts), "nothing was stored");
}

#[tokio::test]
async fn a_delete_the_backend_fails_for_an_earlier_version_changes_nothing_and_a_retry_completes() {
    let r = rig();
    send(&r, secret_req(NAME, json!({"value": "one", "connectors": ["alice/conn"]}))).await;
    let old = version(&r, NAME);
    r.vault.fail("delete");
    stored(&r, NAME, "two").await;
    let (before, stays) = (record(&r, NAME), old.clone());
    r.vault.on(move |op, _, v| if op == "delete" && v == stays { Act::Fail } else { Act::Go });
    let res = send(&r, delete(NAME)).await;
    assert_eq!((res.status, res.code()), (StatusCode::SERVICE_UNAVAILABLE, "unavailable"));
    assert!(!res.text.contains(CANARY), "the backend's own text stays out");
    assert_eq!(record(&r, NAME), before, "the record is unchanged");
    assert_eq!(used(&r, NAME, "alice", "alice/conn").unwrap(), b"two", "and the secret still works");
    r.vault.heal();
    assert_eq!(send(&r, delete(NAME)).await.status, StatusCode::NO_CONTENT);
    assert!(r.vault.versions(NAME).is_empty() && record(&r, NAME).is_empty());
}

#[tokio::test]
async fn a_delete_the_backend_fails_for_the_value_in_service_leaves_a_record_a_retry_or_a_new_value_ends() {
    for retry in [true, false] {
        for act in [Act::Fail, Act::FailAfter] {
            let r = rig();
            send(&r, secret_req(NAME, json!({"value": "one", "connectors": ["alice/conn"]}))).await;
            r.vault.on(move |op, _, _| if op == "delete" { act } else { Act::Go });
            assert_eq!(send(&r, delete(NAME)).await.status, StatusCode::SERVICE_UNAVAILABLE);
            r.vault.heal();
            assert!(!record(&r, NAME).is_empty(), "the record stays, so the caller can finish");
            let gone = act == Act::FailAfter;
            assert_eq!(matches!(used(&r, NAME, "alice", "alice/conn"), Err(Refused::NoValue)), gone);
            // A write without a value is still answered, and gives the secret no value back.
            let res = send(&r, secret_req(NAME, json!({"verifiers": []}))).await;
            assert_eq!(res.status, StatusCode::OK);
            assert_eq!(matches!(used(&r, NAME, "alice", "alice/conn"), Err(Refused::NoValue)), gone);
            if retry {
                assert_eq!(send(&r, delete(NAME)).await.status, StatusCode::NO_CONTENT);
                assert!(r.vault.versions(NAME).is_empty() && record(&r, NAME).is_empty());
            } else {
                stored(&r, NAME, "two").await;
                assert_eq!(used(&r, NAME, "alice", "alice/conn").unwrap(), b"two");
                assert_agree(&r, NAME, "after a new value");
            }
        }
    }
}

/// The values are gone and the record's own removal fails: the retry finds nothing to remove and completes.
#[tokio::test]
async fn a_delete_whose_record_stays_is_finished_by_a_retry() {
    let store = FaultStore::new(Arc::new(MemStore::new()));
    let r = rig_with(Opts { store: Some(store.clone()), ..Opts::default() }, |_| {});
    stored(&r, NAME, "one").await;
    store.fail_delete_attrs(&record_key(NAME));
    assert_eq!(send(&r, delete(NAME)).await.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(r.vault.versions(NAME).is_empty() && !record(&r, NAME).is_empty());
    store.heal();
    assert_eq!(send(&r, delete(NAME)).await.status, StatusCode::NO_CONTENT);
    assert_eq!(send(&r, get(NAME)).await.status, StatusCode::NOT_FOUND);
}

// ---- writes that meet -----------------------------------------------------------------------------

/// T2: whichever rotation comes last, the backend holds the version the record names, and no other.
#[test]
fn two_rotations_at_once_leave_the_value_the_record_names() {
    for held in ["put", "delete"] {
        let r = Arc::new(rig());
        store_secret(&r.exec, "alice", NAME, "one", &[]).unwrap();
        let rotate = |value: &str| secret_req(NAME, json!({ "value": value }));
        let (a, b) = while_held(&r, held, rotate("two"), rotate("three"));
        assert_eq!((a.0, b.0), (StatusCode::OK, StatusCode::OK), "{a:?} {b:?}");
        assert_agree(&r, NAME, held);
        assert_eq!(r.vault.value(NAME, &version(&r, NAME)), Some(b"three".to_vec()));
    }
}

#[test]
fn a_put_that_meets_a_delete_creates_the_secret_anew() {
    let r = Arc::new(rig());
    store_secret(&r.exec, "alice", NAME, "one", &["alice/conn"]).unwrap();
    let (gone, made) = while_held(&r, "delete", delete(NAME), secret_req(NAME, json!({"value": "two"})));
    assert_eq!((gone.0, made.0), (StatusCode::NO_CONTENT, StatusCode::CREATED), "{gone:?} {made:?}");
    assert_agree(&r, NAME, "after both");
    assert!(!record(&r, NAME).contains_key("connectors"), "nothing of the deleted secret is kept");
}

#[test]
fn a_delete_that_meets_a_put_removes_what_the_put_stored() {
    let r = Arc::new(rig());
    store_secret(&r.exec, "alice", NAME, "one", &[]).unwrap();
    let (turned, gone) = while_held(&r, "put", secret_req(NAME, json!({"value": "two"})), delete(NAME));
    assert_eq!((turned.0, gone.0), (StatusCode::OK, StatusCode::NO_CONTENT), "{turned:?} {gone:?}");
    assert!(r.vault.versions(NAME).is_empty() && record(&r, NAME).is_empty());
}

/// The precondition is judged on the record as it is when the write or the `DELETE` has its turn.
#[test]
fn if_match_is_judged_after_the_write_it_met() {
    let tag = |r: &Rig| r.exec.secrets().secret_get(NAME, &who("alice")).unwrap().unwrap().etag;
    let r = Arc::new(rig());
    store_secret(&r.exec, "alice", NAME, "one", &[]).unwrap();
    let old = tag(&r);
    let rotate = secret_req(NAME, json!({"value": "two"}));
    let (turned, refused) = while_held(&r, "put", rotate.clone(), delete(NAME).header("if-match", &old));
    assert_eq!((turned.0, refused.0), (StatusCode::OK, StatusCode::PRECONDITION_FAILED), "{refused:?}");
    assert_eq!(r.vault.value(NAME, &version(&r, NAME)), Some(b"two".to_vec()), "the answered write stands");

    let current = tag(&r);
    let (gone, refused) = while_held(&r, "delete", delete(NAME), rotate.header("if-match", &current));
    assert_eq!((gone.0, refused.0), (StatusCode::NO_CONTENT, StatusCode::PRECONDITION_FAILED), "{refused:?}");
    assert!(r.vault.versions(NAME).is_empty() && record(&r, NAME).is_empty(), "and nothing was created");
}

// ---- what the backend is asked ---------------------------------------------------------------------

/// U+0000, a line break and other scripts are parts of a value like any other.
#[tokio::test]
async fn the_backend_gets_the_bytes_of_the_value() {
    let r = rig();
    for value in ["a\0b", "\0", "", " lead and trail \r\n", "\"quoted\\\"", "é ß 鍵 🔑"] {
        stored(&r, NAME, value).await;
        assert_eq!(r.vault.value(NAME, &version(&r, NAME)), Some(value.as_bytes().to_vec()), "{value:?}");
        assert_agree(&r, NAME, value);
    }
}

/// The refusals of a stored secret; `creation_rules_tests` has those of a free name, each without a backend write.
#[tokio::test]
async fn a_refused_write_or_delete_never_calls_the_backend() {
    let r = rig();
    stored(&r, NAME, "one").await;
    let shared = json!({"$policy": {"read": ["owner", "sub:bob"], "write": ["owner"], "delete": ["owner"]}});
    assert_eq!(send(&r, secret_req(NAME, shared)).await.status, StatusCode::OK);
    let (before, calls) = (record(&r, NAME), |r: &Rig| r.vault.calls("put") + r.vault.calls("delete"));
    let asked = calls(&r);
    let turn = || secret_req(NAME, json!({"value": "two"}));
    for (what, request, want) in [
        ("a reader's PUT", turn().by("bob"), StatusCode::FORBIDDEN),
        ("a reader's DELETE", delete(NAME).by("bob"), StatusCode::FORBIDDEN),
        ("a stranger's DELETE", delete(NAME).by("carol"), StatusCode::NOT_FOUND),
        ("a stale PUT", turn().header("if-match", "\"stale\""), StatusCode::PRECONDITION_FAILED),
        ("a PUT for a free name", turn().header("if-none-match", "*"), StatusCode::PRECONDITION_FAILED),
        ("a stale DELETE", delete(NAME).header("if-match", "\"stale\""), StatusCode::PRECONDITION_FAILED),
    ] {
        let res = send(&r, request).await;
        assert_eq!(res.status, want, "{what}");
        assert_eq!(calls(&r), asked, "{what} called the backend");
        assert_eq!(record(&r, NAME), before, "{what} changed the record");
    }
    assert_eq!(send(&r, turn()).await.status, StatusCode::OK, "control: the owner's PUT");
    assert!(calls(&r) > asked, "control: it reached the backend");
}

/// A record whose `$policy` cannot be read decides nothing: `503`, for the owner too, and the backend is not asked.
#[tokio::test]
async fn a_policy_that_does_not_parse_is_unavailable_and_never_a_decision() {
    let r = rig();
    stored(&r, NAME, "one").await;
    let mut broken = record(&r, NAME);
    broken.insert("$policy".into(), "not a policy".into());
    r.store.put_attrs(&record_key(NAME), &broken).unwrap();
    let asked = r.vault.calls("put") + r.vault.calls("delete");
    let mut policy = get(NAME);
    policy.query = "?meta=policy";
    let mut access = get(NAME);
    access.query = "?meta=access";
    let open = json!({"$policy": {"read": ["owner"]}});
    for (what, request) in [
        ("PUT of a value", secret_req(NAME, json!({"value": "two"}))),
        ("PUT of a policy", secret_req(NAME, open)),
        ("DELETE", delete(NAME)),
        ("GET", get(NAME)),
        ("?meta=policy", policy),
        ("?meta=access", access),
    ] {
        let res = send(&r, request).await;
        assert_eq!((res.status, res.code()), (StatusCode::SERVICE_UNAVAILABLE, "unavailable"), "{what}");
        assert_eq!(record(&r, NAME), broken, "{what} changed the record");
    }
    assert_eq!(r.vault.calls("put") + r.vault.calls("delete"), asked, "the backend was asked");
}

/// Once the request's time is over, nothing is sent to the backend.
#[test]
fn a_write_past_the_requests_deadline_is_not_sent_to_the_backend() {
    use crate::wasm_exec::secret_records::SecretWrite;
    let r = rig();
    store_secret(&r.exec, "alice", NAME, "one", &[]).unwrap();
    let before = record(&r, NAME);
    let (alice, pre) = (who("alice"), crate::Preconditions::default());
    let write = SecretWrite { value: Some(zeroize::Zeroizing::new(b"two".to_vec())), ..Default::default() };
    let asked = r.vault.calls("put") + r.vault.calls("delete");
    let secrets = r.exec.secrets();
    let origin = crate::ancestry_guard::CreateOrigin::REQUEST;
    crate::wasm_exec::with_request_deadline(Some(std::time::Instant::now()), || {
        for name in [NAME, "ws/new"] {
            let put = secrets.secret_put(name, &alice, &write, &pre, origin);
            assert!(matches!(put, Err(crate::InvokeError::Timeout)), "PUT {name}: {:?}", put.err());
        }
        let gone = secrets.secret_delete(NAME, &alice, &pre);
        assert!(matches!(gone, Err(crate::InvokeError::Timeout)), "DELETE did not time out");
    });
    assert_eq!(r.vault.calls("put") + r.vault.calls("delete"), asked, "the backend was asked");
    assert_eq!(record(&r, NAME), before);
    assert!(record(&r, "ws/new").is_empty());
    let soon = std::time::Instant::now() + Duration::from_secs(60);
    let put = || secrets.secret_put(NAME, &alice, &write, &pre, origin);
    assert!(crate::wasm_exec::with_request_deadline(Some(soon), put).is_ok(), "control: in time");
}

// ---- counting, reown, audit and the planted value -------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_secret_counts_towards_its_owners_object_quota_on_every_store() {
    for b in backends() {
        let tag = uniq("sec-count");
        let _scratch = b.scratch(&tag);
        let owner = format!("{tag}-owner");
        let r = rig_with(Opts { store: Some(b.store.clone()), ..Opts::default() }, |_| {});
        let name = format!("{tag}/key");
        store_secret(&r.exec, &owner, &name, "v", &[]).unwrap();
        assert_eq!(r.store.owner_object_count(&owner).unwrap(), 1, "{}", b.name);
        store_secret(&r.exec, &owner, &name, "w", &[]).unwrap();
        assert_eq!(r.store.owner_object_count(&owner).unwrap(), 1, "{} after a rotation", b.name);
        r.exec.secrets().secret_delete(&name, &who(&owner), &crate::Preconditions::default()).unwrap();
        assert_eq!(r.store.owner_object_count(&owner).unwrap(), 0, "{} after the delete", b.name);
        store_secret(&r.exec, &owner, &name, "x", &[]).unwrap();
    }
}

/// Whether `text` quotes the beginning or the end of [`CANARY`], or its base64 form as the backends keep it.
fn holds_a_trace(text: &str) -> bool {
    use base64::Engine as _;
    let coded = base64::engine::general_purpose::STANDARD.encode(CANARY);
    let middle = coded.len() / 2;
    [&CANARY[..10], &CANARY[CANARY.len() - 10..], &coded[middle - 5..middle + 5]].iter().any(|t| text.contains(t))
}

/// What `f` recorded: every event with its fields, and every span with its own.
fn captured<T>(f: impl std::future::Future<Output = T>) -> (T, Vec<String>) {
    use tracing_subscriber::layer::SubscriberExt as _;
    crate::telemetry::test_capture::keep_callsite_registry_in_many_mode();
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let out = tracing::subscriber::with_default(tracing_subscriber::registry().with(layer.clone()), || {
        tracing::callsite::rebuild_interest_cache();
        rt.block_on(f)
    });
    // Waits for work that outlived its request.
    drop(rt);
    let mut seen: Vec<String> = layer.events().iter().map(|e| format!("{} {:?}", e.target, e.fields)).collect();
    seen.extend(layer.spans().iter().map(|s| format!("span {} {:?}", s.name, s.fields)));
    (out, seen)
}

/// Two callers whose names look alike differ in the log. A secret's own name is printable ASCII.
#[test]
fn a_caller_with_an_unseen_character_is_escaped_in_the_audit_line() {
    let r = rig();
    for (sub, shown) in [("ali\u{3164}ce", r"ali\u{3164}ce"), ("ali\u{200b}ce", r"ali\u{200b}ce")] {
        let (res, events) = captured(send(&r, get(NAME).by(sub)));
        let line = events.iter().find(|e| e.contains("secrets-audit:")).expect("an audit line").replace(r"\\", r"\");
        assert!(line.contains(&format!("principal={shown} ")), "{}: {line}", res.status);
    }
}

#[test]
fn every_request_writes_one_audit_line_with_its_operation_and_outcome() {
    let r = rig();
    let named = |op: &str, who: &str, outcome: &str| (op.to_string(), who.to_string(), outcome.to_string());
    let mut policy = get(NAME);
    policy.query = "?meta=policy";
    let mut access = get(NAME);
    access.query = "?meta=access";
    let mut anonymous = secret_req(NAME, json!({"value": CANARY}));
    anonymous.token = None;
    let cases = [
        (secret_req(NAME, json!({"value": CANARY})), named("create", "alice", "ok")),
        (secret_req(NAME, json!({"value": CANARY})), named("rotate", "alice", "ok")),
        (secret_req(NAME, json!({"connectors": []})), named("update", "alice", "ok")),
        (get(NAME), named("get", "alice", "ok")),
        (policy, named("policy", "alice", "ok")),
        (access, named("access", "alice", "ok")),
        (Req::new("GET", "/secrets").by("alice"), named("list", "alice", "ok")),
        (secret_req(NAME, json!({"value": 7})), named("put", "alice", "refused")),
        (secret_req(NAME, json!({"value": CANARY})).by("bob"), named("put", "bob", "")),
        (anonymous, named("put", "", "denied")),
        (delete(NAME).by("bob"), named("delete", "bob", "not-found")),
        (delete(NAME), named("delete", "alice", "ok")),
        (delete(NAME), named("delete", "alice", "not-found")),
    ];
    for (i, (request, (op, caller, outcome))) in cases.into_iter().enumerate() {
        let (res, events) = captured(send(&r, request));
        let lines: Vec<&String> = events.iter().filter(|e| e.contains("secrets-audit:")).collect();
        assert_eq!(lines.len(), 1, "case {i} ({}): {events:#?}", res.status);
        for part in [op, caller, outcome].iter().filter(|p| !p.is_empty()) {
            assert!(lines[0].contains(part.as_str()), "case {i}: no {part:?} in {}", lines[0]);
        }
        assert!(!events.iter().any(|e| holds_a_trace(e)), "case {i} logs a part of the value: {events:#?}");
        // Without the time, whose digits can be any.
        let (line, _) = lines[0].split_once(" ts=").expect("the line ends in the time");
        assert!(!line.contains(&CANARY.len().to_string()), "case {i} logs the value's length: {line}");
    }
}

/// A fault is no refusal: a backend that fails is `unavailable`, and work that ends without an answer or past the
/// request's deadline is an `error`.
#[test]
fn a_fault_has_an_audit_line_of_its_own() {
    for (backend, status, outcome) in [
        ("fails", StatusCode::SERVICE_UNAVAILABLE, "outcome=unavailable"),
        ("panics", StatusCode::INTERNAL_SERVER_ERROR, "outcome=error"),
        ("is asked too late", StatusCode::GATEWAY_TIMEOUT, "outcome=error"),
    ] {
        let r = rig();
        let mut request = secret_req(NAME, json!({"value": CANARY}));
        match backend {
            "fails" => r.vault.fail("put"),
            "is asked too late" => request.deadline = Some(std::time::Instant::now()),
            _ => r.vault.on(|_, _, _| panic!("{CANARY}")),
        }
        let (res, events) = captured(send(&r, request));
        assert_eq!(res.status, status, "{backend}");
        assert!(!holds_a_trace(&res.text), "{backend}");
        let lines: Vec<&String> = events.iter().filter(|e| e.contains("secrets-audit:")).collect();
        assert_eq!(lines.len(), 1, "{backend}: {events:#?}");
        assert!(lines[0].contains("op=put") && lines[0].contains(outcome), "{backend}: {}", lines[0]);
        assert!(!events.iter().any(|e| holds_a_trace(e)), "{backend} logs a part of the value: {events:#?}");
    }
}

/// A client that goes away and the request timeout both drop the request. Its line is written all the same: with the real
/// outcome where the work had begun, since that work is finished, and as cancelled where it had not.
#[test]
fn a_request_nobody_waits_for_still_writes_its_audit_line() {
    let lines =
        |events: Vec<String>| -> Vec<String> { events.into_iter().filter(|e| e.contains("secrets-audit:")).collect() };
    for (held, request, op) in
        [("put", secret_req(NAME, json!({"value": CANARY})), "op=create"), ("delete", delete(NAME), "op=delete")]
    {
        let r = Arc::new(rig());
        if op == "op=delete" {
            store_secret(&r.exec, "alice", NAME, "v", &[]).unwrap();
        }
        let (open, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        r.vault.on(move |called, _, _| {
            if called == held {
                let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(30));
            }
            Act::Go
        });
        let ((), events) = captured(async {
            let dropped = tokio::time::timeout(Duration::from_millis(300), send(&r, request)).await;
            assert!(dropped.is_err(), "{op}: the backend was to hold the request");
            assert_eq!(r.vault.calls(held), 1, "{op}: the work had begun");
            open.send(()).unwrap();
        });
        let lines = lines(events);
        assert_eq!(lines.len(), 1, "{op}: {lines:?}");
        assert!(lines[0].contains(op) && lines[0].contains("outcome=ok"), "{op}: {lines:?}");
        assert_eq!(record(&r, NAME).is_empty(), op == "op=delete", "{op}: the work was finished");
    }

    let r = rig();
    let ((), events) = captured(async {
        let all = r.st.wasm_limiter.available_permits();
        let _busy = r.st.wasm_limiter.clone().acquire_many_owned(all.try_into().unwrap()).await.unwrap();
        let put = send(&r, secret_req(NAME, json!({"value": CANARY})));
        assert!(tokio::time::timeout(Duration::from_millis(300), put).await.is_err());
    });
    let lines = lines(events);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("op=put") && lines[0].contains("outcome=cancelled"), "{lines:?}");
    assert!(record(&r, NAME).is_empty() && r.vault.calls("put") == 0, "nothing was done");
}

/// No part of a value sent in any request, accepted or refused, and no coded form of it is in an answer, a log event, a span,
/// a bus event or a stored record.
#[test]
fn a_planted_value_is_in_no_answer_log_event_or_record() {
    for b in backends() {
        let tag = uniq("sec-leak");
        let _scratch = b.scratch(&tag);
        let name = format!("{tag}/key");
        let r = rig_with(Opts { store: Some(b.store.clone()), ..Opts::default() }, |_| {});
        let put = |body: Value| secret_req(&name, body);
        let raw = |body: String| Req::new("PUT", &format!("/secrets/{name}")).by("alice").json(body);
        let mut in_the_query = put(json!({"value": "x"}));
        in_the_query.query = "?value=sk-canary-7Q2mZ";
        let requests = vec![
            put(json!({"value": CANARY, "connectors": ["alice/conn"]})),
            put(json!({"value": CANARY})),
            get(&name),
            Req::new("GET", "/secrets").by("alice"),
            put(json!({"value": [CANARY]})),
            put(json!({"value": CANARY, "extra": 1})),
            put(json!({"value": CANARY, "version": "1"})),
            put(json!({"value": CANARY, "connectors": CANARY})),
            put(json!({"value": CANARY, "connectors": [format!("{CANARY}:x")]})),
            put(json!({"value": CANARY, "verifiers": [{"route": CANARY}]})),
            put(json!({"value": CANARY, "$policy": CANARY})),
            put(json!({"value": CANARY, "$owner": CANARY})),
            put(json!({ CANARY: 1 })),
            raw(format!("{{\"value\": \"{CANARY}\"")),
            raw(format!("{{\"value\": \"{CANARY}\", \"value\": \"{CANARY}\"}}")),
            raw(format!("\"{CANARY}\"")),
            in_the_query,
            put(json!({"value": CANARY})).header("if-match", "\"stale\""),
            put(json!({"value": CANARY})).by("bob"),
        ];
        for failing in [false, true] {
            if failing {
                // Its error text holds the value.
                r.vault.on(|op, _, _| if op == "put" { Act::Fail } else { Act::Go });
            }
            for (i, request) in requests.iter().cloned().enumerate() {
                let (res, events) = captured(send(&r, request));
                let what = format!("{} request {i} (failing backend: {failing}): {}", b.name, res.status);
                assert!(!holds_a_trace(&res.text), "{what}: the answer has it");
                assert!(!holds_a_trace(&format!("{:?}", res.headers)), "{what}: a header has it");
                assert!(!events.iter().any(|e| holds_a_trace(e)), "{what}: a log event or a span has it: {events:#?}");
            }
        }
        r.vault.heal();
        let kept = record(&r, &name);
        assert!(!kept.is_empty() && !holds_a_trace(&format!("{kept:?}")), "{}: {kept:?}", b.name);
        for topic in [name.clone(), record_key(&name)] {
            let (sent, _live) = r.exec.event_bus().subscribe(&topic, 0);
            assert!(sent.is_empty(), "{}: a secret has no events, and {topic} got {}", b.name, sent.len());
        }
        if let Some(dir) = b.dir() {
            assert_eq!(files_with_a_trace(dir), Vec::<std::path::PathBuf>::new(), "{}", b.name);
        }
    }
}

fn files_with_a_trace(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().map(Result::unwrap) {
        let path = entry.path();
        if path.is_dir() {
            found.extend(files_with_a_trace(&path));
        } else if holds_a_trace(&String::from_utf8_lossy(&std::fs::read(&path).unwrap())) {
            found.push(path);
        }
    }
    found
}

/// No object route, listing or verb-facing read reaches a record.
#[tokio::test]
async fn a_record_is_no_object() {
    let r = rig();
    stored(&r, NAME, CANARY).await;
    for path in [NAME.to_string(), record_key(NAME), format!("%40secrets/{NAME}")] {
        for method in ["GET", "DELETE"] {
            let res = send(&r, Req::new(method, &format!("/act/{path}")).by("alice")).await;
            assert!(res.status.is_client_error(), "{method} /act/{path}: {}", res.status);
        }
    }
    let listed = send(&r, Req::new("GET", "/act").by("alice")).await;
    assert_eq!(listed.status, StatusCode::OK);
    assert!(!listed.text.contains("stripe"));
    assert!(!record(&r, NAME).is_empty(), "and the DELETEs removed nothing");
}

/// Every listing passes over a record: by path or by a property, up and down, filtered or not, and a row at a time, so
/// that a page also ends next to one. The filter's value is the record's own, and its owner asks. Once a property's read
/// depends on the row, an ordering by it has a page loop of its own.
#[tokio::test(flavor = "multi_thread")]
async fn no_listing_or_shape_names_a_record() {
    let alice = who("alice");
    for b in backends_own_db().await {
        let r = rig_with(Opts { store: Some(b.store.clone()), ..Opts::default() }, |_| {});
        stored(&r, NAME, CANARY).await;
        let held = version(&r, NAME);
        // One object sorts before `@` and one after it.
        for path in ["0/a", "zz/a"] {
            let object = Attrs::from([("$owner".into(), json!("alice")), ("version".into(), json!(held))]);
            r.store.put_attrs(path, &object).unwrap();
        }
        let walk = |order_by: Option<&str>, descending: bool, predicate: Option<(&str, &str)>, what: &str| {
            let what = format!("{}, {what}: {order_by:?} {descending} {}", b.name, predicate.is_some());
            let (mut paths, mut token) = (Vec::new(), None);
            for _ in 0..10 {
                let (rows, next) = r
                    .exec
                    .query_objects("", order_by, descending, predicate, 1, token.as_deref(), &alice)
                    .unwrap_or_else(|e| panic!("{what}: {e:?}"));
                paths.extend(rows.into_iter().map(|row| row.path));
                token = next;
                if token.is_none() {
                    break;
                }
            }
            paths.sort();
            assert_eq!((paths, token), (vec!["0/a".to_string(), "zz/a".to_string()], None), "{what}");
        };
        for what in ["undeclared", "declared"] {
            if what == "declared" {
                declare_members(&r.exec, "zz/{id}:decl", &["version"], vec![Subject::Owner]);
            }
            for order_by in [None, Some("version"), Some("connectors")] {
                for descending in [false, true] {
                    for predicate in [None, Some(("version", held.as_str()))] {
                        walk(order_by, descending, predicate, what);
                    }
                }
            }
        }
        for prefix in ["@", "@secrets/", "@secrets/ws/"] {
            let rows = r.exec.query_objects(prefix, None, false, None, 10, None, &alice).map(|(rows, _)| rows.len());
            assert!(matches!(rows, Ok(0) | Err(_)), "{}: {prefix}: {rows:?}", b.name);
        }
        for path in ["", "@secrets", "@secrets/ws"] {
            let shape = r.exec.ctx().object_shape(path, &alice);
            assert!(
                !shape.children.iter().any(|c| c.contains("secrets") || c.contains("stripe")),
                "{}: {path}",
                b.name
            );
        }
    }
}

/// A listing shows what is stored, on a store that leaves out every member a load does not name: a record that is loaded
/// in part would show its lists as empty.
#[tokio::test(flavor = "multi_thread")]
async fn a_listing_of_secrets_loads_whole_records() {
    for b in backends_own_db().await {
        let store = FaultStore::new(b.store.clone());
        store.leave_out_unasked();
        let r = rig_with(Opts { store: Some(store.clone()), ..Opts::default() }, |_| {});
        let (connectors, verifiers) =
            (json!(["ws/connectors/pay"]), json!([{"route": "hooks/pay:recv", "owner": "alice"}]));
        let lists = json!({"value": CANARY, "connectors": connectors, "verifiers": verifiers});
        let res = send(&r, secret_req(NAME, lists)).await;
        assert!(res.status.is_success(), "{}: {}", b.name, res.status);
        store.take_loads();
        let listed = send(&r, Req::new("GET", "/secrets").by("alice")).await;
        let want = json!([{
            "name": NAME, "version": version(&r, NAME), "connectors": connectors, "verifiers": verifiers,
        }]);
        assert_eq!(listed.json["secrets"], want, "{}", b.name);
        let loads = store.take_loads();
        assert!(!loads.is_empty() && loads.iter().all(|l| l.names.is_none()), "{}: a load named its members", b.name);
    }
}

#[tokio::test]
async fn a_host_without_a_backend_has_no_secrets() {
    let r = rig_with(Opts { no_secrets: true, ..Opts::default() }, |_| {});
    for request in [get(NAME), delete(NAME), secret_req(NAME, json!({"value": CANARY})), Req::new("GET", "/secrets")] {
        let res = send(&r, request).await;
        assert_eq!((res.status, res.code()), (StatusCode::NOT_FOUND, "not-found"));
        assert!(!res.text.contains(CANARY));
    }
}
