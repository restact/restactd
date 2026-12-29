//! A reference's own `write` grant: a caller it admits may seal it or set its members, with or without
//! `read`, under a marked anchor too (ADR-0087 D6). Every store backend; in-process executor.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::http::{header, StatusCode};
use serde_json::{json, Value};
use zeroize::Zeroizing;

use crate::policy::{PropAcl, PropScope, PropertyDef, Subject};
use crate::store::Attrs;
use crate::tests::grants_tests::{backends, uniq, Backend};
use crate::tests::secret_seal_tests::*;
use crate::wasm_exec::{InvokeError, NativeCtx, NativeHandler, NativeVerbSpec, VerbKind};

/// Slot grantees: name, and whether the slot lets them read it. The anchor admits the first two only.
const GRANTEES: [(&str, bool); 4] = [("bob", false), ("erin", true), ("dave", false), ("carol", true)];
/// No grant on the slot: an anchor editor, an anchor reader, a stranger, an anchor writer who cannot read it.
const OTHERS: [&str; 4] = ["ed", "rita", "mallory", "wanda"];

fn slot_policy() -> Value {
    json!({"read": ["owner", "sub:erin", "sub:carol"],
           "write": ["owner", "sub:bob", "sub:erin", "sub:dave", "sub:carol"], "delete": ["owner"]})
}

fn rig_on(b: &Backend) -> Rig {
    rig_with(Opts { governed: true, store: Some(b.store.clone()), ..Opts::default() }, |_| {})
}

async fn mark_anchor(r: &Rig, tag: &str) {
    set_policy(
        r,
        tag,
        json!({"inherit": true,
        "read": ["owner", "sub:bob", "sub:erin", "sub:ed", "sub:rita"],
        "write": ["owner", "sub:bob", "sub:erin", "sub:ed", "sub:wanda"], "delete": ["owner"]}),
    )
    .await;
}

/// A slot sealed by alice whose own policy is [`slot_policy`].
async fn granted_slot(r: &Rig, tag: &str) -> String {
    let slot = format!("{tag}/secrets/s1");
    sealed(r, seal_value(&slot), "1", "alice creates").await;
    set_policy(r, &slot, slot_policy()).await;
    slot
}

fn version_of(r: &Rig, path: &str) -> u64 {
    attrs(r, path).get("version").and_then(Value::as_str).and_then(|v| v.parse().ok()).unwrap_or(0)
}

/// The stored attributes without the stamps every write renews.
fn without_write_stamps(mut a: Attrs) -> Attrs {
    a.remove("$update_time");
    a.remove("$provenance");
    a
}

fn check(bad: &mut Vec<String>, ok: bool, what: String) {
    if !ok {
        bad.push(what);
    }
}

fn audit_lines(f: impl FnOnce()) -> Vec<String> {
    use tracing_subscriber::layer::SubscriberExt;
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    f();
    drop(guard);
    layer
        .events()
        .iter()
        .filter_map(|e| e.fields.get("message").cloned())
        .filter(|m| m.starts_with("secrets-audit:"))
        .collect()
}

/// `seal` over HTTP and through the core (for its audit line), a member PUT and an empty PUT by one grantee.
async fn grantee_writes(r: &Rig, slot: &str, who_: &str, reads: bool, at: &str, bad: &mut Vec<String>) {
    let next = version_of(r, slot) + 1;
    let policy = attrs(r, slot).get("$policy").cloned();
    let value = format!("sk-{who_}");
    let res = send(r, seal_req(slot, json!({"value": value})).by(who_)).await;
    check(
        bad,
        res.status == StatusCode::OK && res.json == json!({"version": next.to_string()}),
        format!("{at} {who_} seal: {} {}", res.status, res.text),
    );
    check(bad, version_of(r, slot) == next, format!("{at} {who_} seal: stored version {}", version_of(r, slot)));
    check(
        bad,
        r.backend.puts().last() == Some(&(slot.to_string(), value.clone().into_bytes())),
        format!("{at} {who_} seal: the backend did not take the value"),
    );

    let mut outcome = None;
    let lines = tokio::task::block_in_place(|| {
        audit_lines(|| {
            outcome = Some(crate::executors::Executor::secret_seal(
                &*r.exec,
                slot,
                &who(who_),
                Zeroizing::new(value.clone().into_bytes()),
                None,
                crate::ancestry_guard::CreateOrigin::REQUEST,
            ));
        })
    });
    let expected = format!("secrets-audit: op=rotate path={slot} principal={who_} outcome=ok ts=");
    check(
        bad,
        matches!(outcome, Some(Ok(_))) && lines.len() == 1 && lines[0].starts_with(&expected),
        format!("{at} {who_} audit: {lines:?}"),
    );

    let version = version_of(r, slot);
    let note = format!("n-{who_}");
    let res = send(r, put_req(slot, json!({"note": note})).by(who_)).await;
    check(
        bad,
        res.status == StatusCode::NO_CONTENT && res.text.is_empty(),
        format!("{at} {who_} member PUT: {} {}", res.status, res.text),
    );
    check(bad, !res.headers.contains_key(header::ETAG), format!("{at} {who_} member PUT: an ETag"));
    check(bad, attrs(r, slot).get("note") == Some(&json!(note)), format!("{at} {who_} member PUT: not stored"));

    let before = without_write_stamps(attrs(r, slot));
    let res = send(r, put_req(slot, json!({})).by(who_)).await;
    check(bad, res.status == StatusCode::NO_CONTENT, format!("{at} {who_} empty PUT: {} {}", res.status, res.text));
    let after = without_write_stamps(attrs(r, slot));
    check(bad, after == before, format!("{at} {who_} empty PUT changed the slot: {before:?} -> {after:?}"));
    check(
        bad,
        attrs(r, slot).get("$policy").cloned() == policy && version_of(r, slot) == version,
        format!("{at} {who_}: the policy or version moved"),
    );

    let get = send(r, Req::new("GET", &format!("/act/{slot}")).by(who_)).await;
    let want = if reads { StatusCode::OK } else { StatusCode::NOT_FOUND };
    check(bad, get.status == want, format!("{at} {who_} GET: {} (the grant must not widen read)", get.status));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slot_write_grant_seals_and_sets_members_under_a_marked_anchor() {
    let mut bad = Vec::new();
    for b in backends() {
        let tag = uniq("slot-grant");
        let _scratch = b.scratch(&tag);
        let r = rig_on(&b);
        mark_anchor(&r, &tag).await;
        let slot = granted_slot(&r, &tag).await;
        for (who_, reads) in GRANTEES {
            grantee_writes(&r, &slot, who_, reads, b.name, &mut bad).await;
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// Controls: no anchor above the slot, and an ordinary object under the anchor.
#[tokio::test(flavor = "multi_thread")]
async fn without_an_anchor_and_off_the_mount_a_write_grant_is_unchanged() {
    let mut bad = Vec::new();
    for b in backends() {
        let tag = uniq("slot-grant");
        let free = uniq("slot-free");
        let _scratch = b.scratch(&tag);
        let _scratch_free = b.scratch(&free);
        let r = rig_on(&b);
        let slot = granted_slot(&r, &free).await;
        for (who_, reads) in GRANTEES {
            grantee_writes(&r, &slot, who_, reads, b.name, &mut bad).await;
        }

        mark_anchor(&r, &tag).await;
        let plain = format!("{tag}/plain/x");
        send(&r, put_req(&plain, json!({"k": "v"}))).await;
        set_policy(&r, &plain, slot_policy()).await;
        for (who_, _) in GRANTEES {
            let res = send(&r, put_req(&plain, json!({"note": who_})).by(who_)).await;
            check(
                &mut bad,
                res.status == StatusCode::NO_CONTENT && attrs(&r, &plain).get("note") == Some(&json!(who_)),
                format!("{} ordinary object, {who_}: {} {}", b.name, res.status, res.text),
            );
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn setting_or_removing_a_policy_stays_the_anchor_owners_act() {
    let mut bad = Vec::new();
    for b in backends() {
        let tag = uniq("slot-grant");
        let _scratch = b.scratch(&tag);
        let r = rig_on(&b);
        mark_anchor(&r, &tag).await;
        let slot = granted_slot(&r, &tag).await;
        let absent = format!("{tag}/secrets/s2");
        let wide = json!({"$policy": {"read": ["owner"], "write": ["owner", "sub:mallory"], "delete": ["owner"]}});
        for who_ in GRANTEES.map(|g| g.0).into_iter().chain(OTHERS) {
            let reads = GRANTEES.iter().any(|g| g.0 == who_ && g.1);
            for body in [wide.clone(), json!({"$policy": null})] {
                let before = state_of(&r, &slot);
                let res = send(&r, put_req(&slot, body.clone()).by(who_)).await;
                check(
                    &mut bad,
                    matches!(res.status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND),
                    format!("{} {who_} {body}: {} {}", b.name, res.status, res.text),
                );
                check(&mut bad, state_of(&r, &slot) == before, format!("{} {who_} {body}: it was written", b.name));
                if !reads {
                    let other = send(&r, put_req(&absent, body.clone()).by(who_)).await;
                    check(
                        &mut bad,
                        (res.status, &res.text) == (other.status, &other.text.replace(&absent, &slot)),
                        format!(
                            "{} {who_} {body}: stored {} {} / absent {} {}",
                            b.name, res.status, res.text, other.status, other.text
                        ),
                    );
                }
            }
        }
        // The anchor owner may set it, and even they cannot remove a reference's policy.
        set_policy(&r, &slot, slot_policy()).await;
        let res = send(&r, put_req(&slot, json!({"$policy": null}))).await;
        check(
            &mut bad,
            res.status == StatusCode::UNPROCESSABLE_ENTITY && res.code() == "invalid-input",
            format!("{} owner removal: {}", b.name, res.text),
        );
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caller_with_no_grant_gets_the_absent_slot_answer() {
    let mut bad = Vec::new();
    for b in backends() {
        let tag = uniq("slot-grant");
        let _scratch = b.scratch(&tag);
        let r = rig_on(&b);
        mark_anchor(&r, &tag).await;
        let slot = granted_slot(&r, &tag).await;
        let absent = format!("{tag}/secrets/s2");
        let calls =
            |p: &str| [seal_req(p, json!({"value": CANARY})), put_req(p, json!({"note": "x"})), put_req(p, json!({}))];
        for who_ in OTHERS {
            for (stored, free) in calls(&slot).into_iter().zip(calls(&absent)) {
                let what = format!("{} {who_} {} {}", b.name, stored.method, String::from_utf8_lossy(&stored.body));
                let before = state_of(&r, &slot);
                let a = send(&r, stored.by(who_)).await;
                let z = send(&r, free.by(who_)).await;
                check(&mut bad, a.status.is_client_error(), format!("{what}: {} {}", a.status, a.text));
                check(
                    &mut bad,
                    (a.status, &a.text) == (z.status, &z.text.replace(&absent, &slot)),
                    format!("{what}: stored {} {} / absent {} {}", a.status, a.text, z.status, z.text),
                );
                check(
                    &mut bad,
                    state_of(&r, &slot) == before && attrs(&r, &absent).is_empty(),
                    format!("{what}: something was written"),
                );
            }
        }
        // A grant on one slot creates none.
        for who_ in ["bob", "dave"] {
            for q in calls(&absent) {
                let res = send(&r, q.by(who_)).await;
                check(
                    &mut bad,
                    res.status.is_client_error() && attrs(&r, &absent).is_empty(),
                    format!("{} {who_} at an absent slot: {} {}", b.name, res.status, res.text),
                );
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// A reference path that held an object before the mount was set over it, so it has no `$policy` of its own.
fn seed_premount_object(r: &Rig, tag: &str) -> String {
    let premount = format!("{tag}/secrets/premount");
    let mut seeded = Attrs::new();
    seeded.insert("$owner".into(), json!("alice"));
    seeded.insert("version".into(), json!("1"));
    seeded.insert("note".into(), json!("plain"));
    r.store.put_attrs(&premount, &seeded).expect("seed");
    premount
}

/// Only a reference's own `$policy` grants: wanda inherits the anchor's `write` without `read`, so an object
/// with no `$policy` answers her as an absent path does.
#[tokio::test(flavor = "multi_thread")]
async fn a_premount_object_gives_an_inherited_writer_who_cannot_read_no_grant() {
    let mut bad = Vec::new();
    for b in backends() {
        let tag = uniq("slot-grant");
        let _scratch = b.scratch(&tag);
        let r = rig_on(&b);
        mark_anchor(&r, &tag).await;
        let premount = seed_premount_object(&r, &tag);
        let absent = format!("{tag}/secrets/s2");
        let calls =
            |p: &str| [seal_req(p, json!({"value": CANARY})), put_req(p, json!({"note": "x"})), put_req(p, json!({}))];
        for (stored, free) in calls(&premount).into_iter().zip(calls(&absent)) {
            let what = format!("{} {} {}", b.name, stored.method, String::from_utf8_lossy(&stored.body));
            let before = state_of(&r, &premount);
            let got = send(&r, stored.by("wanda")).await;
            let want = send(&r, free.by("wanda")).await;
            check(
                &mut bad,
                got.status.is_client_error() && state_of(&r, &premount) == before,
                format!("{what}: {} {}", got.status, got.text),
            );
            check(
                &mut bad,
                (got.status, &got.text) == (want.status, &want.text.replace(&absent, &premount)),
                format!("{what}: stored {} {} / absent {} {}", got.status, got.text, want.status, want.text),
            );
        }
        let before = state_of(&r, &premount);
        let res =
            tokio::task::block_in_place(|| r.exec.ctx().object_set_at(&premount, "note", json!("x"), &who("wanda"), 0));
        check(&mut bad, res.is_err() && state_of(&r, &premount) == before, format!("{} set-at: {res:?}", b.name));
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_owner_seals_a_premount_object() {
    let mut bad = Vec::new();
    for b in backends() {
        let tag = uniq("slot-grant");
        let _scratch = b.scratch(&tag);
        let r = rig_on(&b);
        mark_anchor(&r, &tag).await;
        let premount = seed_premount_object(&r, &tag);
        for who_ in ["ed", "bob"] {
            let before = state_of(&r, &premount);
            let res = send(&r, seal_req(&premount, json!({"value": CANARY})).by(who_)).await;
            check(
                &mut bad,
                res.status == StatusCode::FORBIDDEN && state_of(&r, &premount) == before,
                format!("{} {who_}: {} {}", b.name, res.status, res.text),
            );
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// Unbuffered `set-at`, `set-at-if` and `remove-at` run the same write core as the data plane.
#[tokio::test(flavor = "multi_thread")]
async fn a_verb_tier_write_meets_the_same_slot_grant() {
    let mut bad = Vec::new();
    for b in backends() {
        let tag = uniq("slot-grant");
        let _scratch = b.scratch(&tag);
        let r = rig_on(&b);
        mark_anchor(&r, &tag).await;
        let slot = granted_slot(&r, &tag).await;
        let absent = format!("{tag}/secrets/s2");
        tokio::task::block_in_place(|| {
            let ctx = r.exec.ctx();
            for (who_, reads) in GRANTEES {
                let p = who(who_);
                let at = format!("{} {who_}", b.name);
                let set = ctx.object_set_at(&slot, "tag", json!(who_), &p, 0);
                check(
                    &mut bad,
                    set.is_ok() && attrs(&r, &slot).get("tag") == Some(&json!(who_)),
                    format!("{at} set-at: {set:?}"),
                );
                let wrong = ctx.object_set_at_if(&slot, "tag", json!("new"), Some(json!("nobody")), &p, 0);
                check(
                    &mut bad,
                    matches!(wrong, Err(InvokeError::PreconditionFailed(_))),
                    format!("{at} set-at-if wrong: {wrong:?}"),
                );
                let right = ctx.object_set_at_if(&slot, "tag", json!("new"), Some(json!(who_)), &p, 0);
                if reads {
                    check(
                        &mut bad,
                        right.is_ok() && attrs(&r, &slot).get("tag") == Some(&json!("new")),
                        format!("{at} set-at-if right: {right:?}"),
                    );
                } else {
                    check(
                        &mut bad,
                        format!("{right:?}") == format!("{wrong:?}")
                            && attrs(&r, &slot).get("tag") == Some(&json!(who_)),
                        format!("{at} set-at-if right: {right:?}"),
                    );
                }
                for round in ["set", "unset"] {
                    let removed = ctx.object_remove_at(&slot, "tag", &p);
                    check(
                        &mut bad,
                        removed.is_ok() && !attrs(&r, &slot).contains_key("tag"),
                        format!("{at} remove-at, member {round}: {removed:?}"),
                    );
                }
            }
            for who_ in OTHERS {
                let p = who(who_);
                let before = state_of(&r, &slot);
                let calls = |path: &str| {
                    [
                        format!("{:?}", ctx.object_set_at(path, "tag", json!("x"), &p, 0)),
                        format!("{:?}", ctx.object_set_at_if(path, "tag", json!("x"), None, &p, 0).map(|_| ())),
                        format!("{:?}", ctx.object_remove_at(path, "tag", &p)),
                    ]
                };
                let (got, want) = (calls(&slot), calls(&absent).map(|s| s.replace(&absent, &slot)));
                check(
                    &mut bad,
                    got == want
                        && got.iter().all(|s| s.starts_with("Err"))
                        && state_of(&r, &slot) == before
                        && attrs(&r, &absent).is_empty(),
                    format!("{} {who_}: stored {got:?} / absent {want:?}", b.name),
                );
            }
        });
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn if_version_by_a_grantee_who_cannot_read_never_compares() {
    let mut bad = Vec::new();
    for b in backends() {
        let tag = uniq("slot-grant");
        let _scratch = b.scratch(&tag);
        let r = rig_on(&b);
        mark_anchor(&r, &tag).await;
        let slot = granted_slot(&r, &tag).await;
        for (who_, reads) in GRANTEES {
            let current = version_of(&r, &slot).to_string();
            let before = state_of(&r, &slot);
            let wrong = send(&r, seal_req(&slot, json!({"value": CANARY, "ifVersion": "99"})).by(who_)).await;
            check(
                &mut bad,
                wrong.status == StatusCode::PRECONDITION_FAILED
                    && wrong.detail() == MISMATCH
                    && state_of(&r, &slot) == before,
                format!("{} {who_} wrong: {} {}", b.name, wrong.status, wrong.text),
            );
            let right = send(&r, seal_req(&slot, json!({"value": CANARY, "ifVersion": current})).by(who_)).await;
            if reads {
                check(&mut bad, right.status == StatusCode::OK, format!("{} {who_} right: {}", b.name, right.text));
            } else {
                check(
                    &mut bad,
                    (right.status, &right.text) == (wrong.status, &wrong.text) && state_of(&r, &slot) == before,
                    format!("{} {who_} right: {} {}", b.name, right.status, right.text),
                );
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// Runs `set <name>`, `remove <name>`, `setat <path> <name>` and `rmat <path> <name>` lines, one answer each.
/// `unread <anchor>` takes ed's `read` of the anchor away while the writes are held.
fn writes(store: Arc<dyn crate::store::Store>) -> NativeHandler {
    Arc::new(move |ctx: &mut NativeCtx| {
        let input = String::from_utf8_lossy(ctx.input()).to_string();
        let mut out = Vec::new();
        for line in input.lines() {
            let w: Vec<&str> = line.split(' ').collect();
            let res = match w[0] {
                "set" => ctx.set(w[1], "held"),
                "remove" => ctx.remove(w[1]),
                "setat" => ctx.set_at(w[1], w[2], "held"),
                "rmat" => ctx.remove_at(w[1], w[2]),
                _ => {
                    let mut anchor = store.get_attrs(w[1]).expect("anchor");
                    let mut policy: Value =
                        serde_json::from_str(anchor["$policy"].as_str().expect("text")).expect("json");
                    policy["read"].as_array_mut().expect("anchor read").retain(|s| s != "sub:ed");
                    anchor.insert("$policy".into(), json!(policy.to_string()));
                    store.put_attrs(w[1], &anchor).expect("anchor");
                    Ok(())
                }
            };
            out.push(match res {
                Ok(()) => "ok".to_string(),
                Err(e) => format!("ERR:{}:{}", e.code, e.message),
            });
        }
        Ok(out.join("\n").into_bytes())
    })
}

/// A write-once member any caller's ACL admits, so only the object's own gates and `final` decide.
fn once() -> PropertyDef {
    PropertyDef {
        name: "once".into(),
        scope: PropScope::Instance,
        final_: true,
        ty: None,
        default: None,
        inherit: false,
        acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Public] },
    }
}

/// Stores a value in `once`, so a further write of it is `property-final`.
fn set_once(r: &Rig, path: &str) {
    let mut stored = attrs(r, path);
    stored.insert("once".into(), json!("set"));
    r.store.put_attrs(path, &stored).expect("seed");
}

/// A rig with `poke` deployed on `{tag}`'s references, on an ordinary object and on a runner beside them.
fn held_rig(b: &Backend, tag: &str, atomic: bool) -> Rig {
    let opts = Opts { governed: true, store: Some(b.store.clone()), atomic, ..Opts::default() };
    let store = b.store.clone();
    rig_with(opts, |e| {
        for pattern in ["secrets", "plain", "runner"] {
            let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
            spec.granted_data = true;
            spec.data_properties = vec![once()];
            e.register_native_verb(&format!("{tag}/{pattern}/{{id}}:poke"), spec, writes(store.clone()));
        }
    })
}

async fn poke(r: &Rig, on: &str, by: &str, script: &str) -> (StatusCode, String) {
    let res = send(r, Req::new("POST", &format!("/act/{on}:poke")).by(by).json(script.to_string())).await;
    (res.status, res.text)
}

/// The verb's bound writes and, from a runner beside it, its foreign writes of `name` on `path`.
fn held_calls(tag: &str, path: &str, name: &str) -> [(String, String); 4] {
    let runner = format!("{tag}/runner/r1");
    [
        (path.to_string(), format!("set {name}")),
        (path.to_string(), format!("remove {name}")),
        (runner.clone(), format!("setat {path} {name}")),
        (runner, format!("rmat {path} {name}")),
    ]
}

/// Bound writes are held until the verb returns, and under `atomic-invocation` so are foreign ones.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_write_gives_an_inherited_writer_who_cannot_read_no_grant() {
    let mut bad = Vec::new();
    for (b, atomic) in backends().iter().flat_map(|b| [(b, false), (b, true)]) {
        let tag = uniq("slot-grant");
        let _scratch = b.scratch(&tag);
        let r = held_rig(b, &tag, atomic);
        mark_anchor(&r, &tag).await;
        let premount = seed_premount_object(&r, &tag);
        set_once(&r, &premount);
        let absent = format!("{tag}/secrets/s2");
        let calls =
            |p: &str| ["note", "once"].into_iter().flat_map(|name| held_calls(&tag, p, name)).collect::<Vec<_>>();
        for ((on, script), (free_on, free_script)) in calls(&premount).into_iter().zip(calls(&absent)) {
            let what = format!("{} atomic={atomic} {script}", b.name);
            let before = state_of(&r, &premount);
            let got = poke(&r, &on, "wanda", &script).await;
            let want = poke(&r, &free_on, "wanda", &free_script).await;
            let want = (want.0, want.1.replace(&absent, &premount));
            check(&mut bad, state_of(&r, &premount) == before, format!("{what}: it was written"));
            check(
                &mut bad,
                got == want && got.1.starts_with("ERR:"),
                format!("{what}: stored {got:?} / absent {want:?}"),
            );
            check(&mut bad, attrs(&r, &absent).is_empty(), format!("{what}: the absent reference was written"));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// The held writes of every slot grantee, of an inherited writer who may read, and off the mount.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_write_by_a_grantee_a_reader_or_off_the_mount_is_stored() {
    let mut bad = Vec::new();
    for (b, atomic) in backends().iter().flat_map(|b| [(b, false), (b, true)]) {
        let tag = uniq("slot-grant");
        let _scratch = b.scratch(&tag);
        let r = held_rig(b, &tag, atomic);
        mark_anchor(&r, &tag).await;
        let slot = granted_slot(&r, &tag).await;
        let premount = seed_premount_object(&r, &tag);
        let plain = format!("{tag}/plain/x");
        r.store.put_attrs(&plain, &attrs(&r, &premount)).expect("seed");
        let callers = GRANTEES
            .map(|g| (g.0, slot.as_str()))
            .into_iter()
            .chain([("ed", premount.as_str()), ("wanda", plain.as_str())]);
        for (who_, path) in callers {
            for (on, script) in held_calls(&tag, path, "tag") {
                let removes = script.starts_with("r");
                let mut seeded = attrs(&r, path);
                seeded.insert("tag".into(), json!("seeded"));
                r.store.put_attrs(path, &seeded).expect("seed");
                let got = poke(&r, &on, who_, &script).await;
                let now = attrs(&r, path).get("tag").cloned();
                let want = if removes { None } else { Some(json!("held")) };
                check(
                    &mut bad,
                    got == (StatusCode::OK, "ok".to_string()) && now == want,
                    format!("{} atomic={atomic} {who_} {script}: {got:?}, tag {now:?}", b.name),
                );
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// A grantee may tell that `once` is set. A non-reader's bound `remove` still answers as at an absent object.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_write_of_a_set_final_member_tells_a_grantee_it_is_final() {
    let mut bad = Vec::new();
    for (b, atomic) in backends().iter().flat_map(|b| [(b, false), (b, true)]) {
        let tag = uniq("slot-grant");
        let _scratch = b.scratch(&tag);
        let r = held_rig(b, &tag, atomic);
        mark_anchor(&r, &tag).await;
        let slot = granted_slot(&r, &tag).await;
        set_once(&r, &slot);
        for (who_, reads) in GRANTEES {
            for (on, script) in held_calls(&tag, &slot, "once") {
                let before = state_of(&r, &slot);
                let got = poke(&r, &on, who_, &script).await;
                let code = if script.starts_with("remove") && !reads { "not-found" } else { "property-final" };
                // `final` ends the invocation; the masked `not-found` is the verb's to catch.
                let told = if code == "property-final" {
                    got.0 == StatusCode::CONFLICT && got.1.contains(r#""restact_code":"property-final""#)
                } else {
                    got.0 == StatusCode::OK && got.1.starts_with(&format!("ERR:{code}:"))
                };
                check(
                    &mut bad,
                    told && state_of(&r, &slot) == before,
                    format!("{} atomic={atomic} {who_} {script}: {got:?}", b.name),
                );
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// A policy that cannot be resolved is a store fault before any grant rule, a set `final` member included.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_write_to_an_unresolvable_reference_is_a_store_fault() {
    let mut bad = Vec::new();
    for (b, atomic) in backends().iter().flat_map(|b| [(b, false), (b, true)]) {
        let tag = uniq("slot-grant");
        let _scratch = b.scratch(&tag);
        let r = held_rig(b, &tag, atomic);
        mark_anchor(&r, &tag).await;
        let broken = seed_premount_object(&r, &tag);
        set_once(&r, &broken);
        let mut seeded = attrs(&r, &broken);
        seeded.insert("$policy".into(), json!("nonsense"));
        r.store.put_attrs(&broken, &seeded).expect("seed");
        for who_ in ["wanda", "dave"] {
            for (on, script) in held_calls(&tag, &broken, "once") {
                let before = state_of(&r, &broken);
                let got = poke(&r, &on, who_, &script).await;
                check(
                    &mut bad,
                    got.1.starts_with("ERR:unavailable:") && state_of(&r, &broken) == before,
                    format!("{} atomic={atomic} {who_} {script}: {got:?}", b.name),
                );
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// The commit decides again: a writer who loses `read` while the write is held has it discarded there.
/// Bound writes are held at either consistency level, foreign ones under `atomic-invocation` only.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_write_is_decided_again_at_commit() {
    let mut bad = Vec::new();
    for b in backends() {
        for (atomic, n) in [(false, 0), (false, 1), (true, 0), (true, 1), (true, 2), (true, 3)] {
            let tag = uniq("slot-grant");
            let _scratch = b.scratch(&tag);
            let r = held_rig(&b, &tag, atomic);
            mark_anchor(&r, &tag).await;
            let premount = seed_premount_object(&r, &tag);
            let (on, script) = held_calls(&tag, &premount, "note")[n].clone();
            let before = state_of(&r, &premount);
            let got = poke(&r, &on, "ed", &format!("{script}\nunread {tag}")).await;
            // A discarded set with no delete answers as a stored one (ADR-0046).
            check(
                &mut bad,
                state_of(&r, &premount) == before,
                format!("{} atomic={atomic} {script}: it was written, {got:?}", b.name),
            );
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// An own `$policy` that omits `write` takes the default, and a malformed one decides nothing.
#[tokio::test(flavor = "multi_thread")]
async fn an_own_policy_that_grants_no_write_gives_a_non_reader_none() {
    let mut bad = Vec::new();
    for b in backends() {
        let tag = uniq("slot-grant");
        let _scratch = b.scratch(&tag);
        let r = held_rig(&b, &tag, false);
        mark_anchor(&r, &tag).await;
        let absent = format!("{tag}/secrets/s2");
        let calls =
            |p: &str| [seal_req(p, json!({"value": CANARY})), put_req(p, json!({"note": "x"})), put_req(p, json!({}))];
        let readonly = granted_slot(&r, &tag).await;
        set_policy(&r, &readonly, json!({"read": ["owner"]})).await;
        let broken_slot = format!("{tag}/secrets/broken");
        let mut seeded = attrs(&r, &readonly);
        seeded.insert("$policy".into(), json!("nonsense"));
        r.store.put_attrs(&broken_slot, &seeded).expect("seed");
        for (slot, broken) in [(readonly, false), (broken_slot, true)] {
            let policy = attrs(&r, &slot)["$policy"].clone();
            for who_ in ["wanda", "dave"] {
                for (stored, free) in calls(&slot).into_iter().zip(calls(&absent)) {
                    let what = format!("{} {policy} {who_} {} {:?}", b.name, stored.method, stored.body.len());
                    let before = state_of(&r, &slot);
                    let got = send(&r, stored.by(who_)).await;
                    if broken {
                        check(
                            &mut bad,
                            got.status == StatusCode::SERVICE_UNAVAILABLE && got.code() == "unavailable",
                            format!("{what}: {} {}", got.status, got.text),
                        );
                    } else {
                        let want = send(&r, free.by(who_)).await;
                        check(
                            &mut bad,
                            got.status.is_client_error()
                                && (got.status, &got.text) == (want.status, &want.text.replace(&absent, &slot)),
                            format!(
                                "{what}: stored {} {} / absent {} {}",
                                got.status, got.text, want.status, want.text
                            ),
                        );
                    }
                    check(&mut bad, state_of(&r, &slot) == before, format!("{what}: it was written"));
                }
                let before = state_of(&r, &slot);
                let got = poke(&r, &slot, who_, "set note").await;
                check(
                    &mut bad,
                    state_of(&r, &slot) == before && got.1 != "ok",
                    format!("{} {policy} {who_} bound set: {got:?}", b.name),
                );
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}
