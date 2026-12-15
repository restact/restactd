//! `set-subject` / `set-subject-at` need the caller's consent when the host gives verbs pairwise subjects: the
//! caller's own credential carries the scope `identity:disclose` (a delegated credential never consents).
//! A frame whose principal is the frame's verb owner stores that owner's subject and needs no consent (a
//! `runs_as=owner` frame, a hook frame, a caller invoking a verb they own). A frame running another owner's verb
//! needs the scope even below such a frame. The refusal is `forbidden` with one fixed message and comes before
//! any check of the target.
//!
//! The verb under test is `examples/obj-probe` (see `set_subject_tests`, whose fixture this reuses: alice, bob
//! and carol hold the scope; eve and fay do not). Every Wasm cell runs in process on each store backend and
//! under `RESTACT_ISOLATION=process`, at both consistency levels.
//!
//! One filter selects the file: `cargo test -p restactd --lib set_subject_consent_`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::tests::grants_exchange_tests::{ok, xchg, ACCESS_TYPE};
use crate::tests::grants_tests::{create, token};
use crate::tests::set_subject_tests::{have_probe, have_runner, lanes, root_path, split, Cfg, Fx, ANON_RW, OWNER_ONLY, PROBE_REL, PY_REL};

/// The refusal a verb author reads: fixed, naming no principal.
const CONSENT: &str = "set-subject needs the caller's consent to store their identity: the caller's credential must carry the identity:disclose scope (a delegated credential cannot give it); a verb deployed with runs_as=owner stores its owner's subject instead";

/// The refusal a lent frame gets for a verb of an owner its lender did not choose (restactd#2156): fixed, naming no principal.
const REACH: &str = "a verb in this request would run with lent authority, but the verb it reaches belongs to another principal that neither lends this authority nor was chosen by the calling verb's owner";

fn assert_reach_refusal(line: &str, fx: &Fx, label: &str) {
    let (code, msg) = split(line);
    assert_eq!(code, "unavailable", "{label}: {line}");
    assert_eq!(msg, REACH, "{label}: the fixed reach message");
    for who in [&fx.alice_s, &fx.bob_s, &fx.carol_s, &fx.eve_s, &fx.fay_s] {
        assert!(!msg.contains(who.as_str()), "{label}: the message names a principal");
    }
}

fn assert_consent_refusal(line: &str, fx: &Fx, label: &str) {
    let (code, msg) = split(line);
    assert_eq!(code, "forbidden", "{label}: {line}");
    assert_eq!(msg, CONSENT, "{label}: the fixed consent message");
    for who in [&fx.alice_s, &fx.bob_s, &fx.carol_s, &fx.eve_s, &fx.fay_s] {
        assert!(!msg.contains(who.as_str()), "{label}: the message names a principal");
    }
}

/// The object's data members as its owner reads them, without `$` bookkeeping.
async fn members(fx: &Fx, path: &str) -> Value {
    let r = fx.get(&fx.alice, path).await;
    let mut v: Value = serde_json::from_str(&r.text).unwrap_or(Value::Null);
    if let Some(o) = v.as_object_mut() {
        o.retain(|k, _| !k.starts_with('$'));
    }
    v
}

async fn seeded(fx: &Fx, name: &str, policy: &str) -> String {
    let p = fx.p(name);
    fx.seed(&p, policy, json!({"a":"1"})).await;
    p
}

// ---- cells ---------------------------------------------------------------------------------------

/// An authenticated caller without the scope is refused on both ops and nothing is stored.
async fn unscoped_refused(fx: &Fx, n: &str) {
    let (home, other) = (seeded(fx, "u-home", ANON_RW).await, seeded(fx, "u-other", ANON_RW).await);
    let (b1, b2) = (fx.attrs(&home), fx.attrs(&other));
    let m = fx.mark(&other).await;
    let out = fx.run(Some(&fx.eve), "run", &home, &format!("setsubject for\nsetsubjectat {other} for")).await;
    assert_eq!(out.len(), 2, "[{n}] {out:?}");
    for l in &out {
        assert_consent_refusal(l, fx, &format!("[{n}] unscoped"));
    }
    assert!(fx.for_of(&home).await.is_none() && fx.for_of(&other).await.is_none(), "[{n}] nothing was stored");
    assert_eq!((fx.attrs(&home), fx.attrs(&other)), (b1, b2), "[{n}] the store is unchanged");
    assert_eq!(fx.mark(&other).await, m, "[{n}] no event and no hook run");
}

/// A refused line behaves as any refused write does: the invocation goes on and its other writes stand
/// (under atomic invocation too), compared against a refused plain `set-at` in the same lane.
async fn unscoped_refusal_is_like_any_refused_write(fx: &Fx, n: &str) {
    let (a, b) = (seeded(fx, "k-a", ANON_RW).await, seeded(fx, "k-b", ANON_RW).await);
    let hidden = fx.p("k-hidden");
    fx.seed(&hidden, OWNER_ONLY, json!({"a":"1"})).await;
    let out = fx.run(Some(&fx.eve), "run", &a, "set note v1\nsetsubject for\nset note2 v2").await;
    assert_eq!((out[0].as_str(), out[2].as_str()), ("ok", "ok"), "[{n}] {out:?}");
    assert_consent_refusal(&out[1], fx, &format!("[{n}] mid-invocation"));
    let ctl = fx.run(Some(&fx.eve), "run", &b, &format!("set note v1\nsetat {hidden} x y\nset note2 v2")).await;
    assert!(split(&ctl[1]).0 != "ok", "[{n}] control: the plain write is refused: {ctl:?}");
    let (ma, mb) = (members(fx, &a).await, members(fx, &b).await);
    assert_eq!(ma, mb, "[{n}] the refusal leaves the invocation's other writes as a refused plain write does");
    assert_eq!(ma["note"], json!("v1"), "[{n}] control: the other writes did commit (else the comparison is vacuous)");
    assert!(ma.get("for").is_none(), "[{n}] nothing was stored for the refused write");
}

/// With the scope, both ops store the REAL subject.
async fn scoped_succeeds(fx: &Fx, n: &str) {
    let (home, other) = (seeded(fx, "s-home", ANON_RW).await, seeded(fx, "s-other", ANON_RW).await);
    let out = fx.run(Some(&fx.bob), "run", &home, &format!("setsubject for\nsetsubjectat {other} for")).await;
    assert_eq!(out, ["ok", "ok"], "[{n}] {out:?}");
    assert_eq!(fx.for_of(&home).await.unwrap_or_default(), fx.bob_s, "[{n}] the real subject, bound");
    assert_eq!(fx.for_of(&other).await.unwrap_or_default(), fx.bob_s, "[{n}] the real subject, foreign");
}

/// The consent refusal is the first answer about the target: an unwritable, unreadable, unaddressable or
/// absent target all give it, and the scoped control proves the targets really are refused otherwise.
async fn refusal_precedes_target_checks(fx: &Fx, n: &str) {
    let home = seeded(fx, "t-home", ANON_RW).await;
    let hidden = fx.p("t-hidden");
    fx.seed(&hidden, OWNER_ONLY, json!({"a":"1"})).await;
    let absent = fx.p("t-absent");
    let long = "a".repeat(1025);
    let targets = [hidden.clone(), "@shared/x".to_string(), long, "a\u{0}b".to_string(), absent.clone()];
    for t in &targets {
        let out = fx.run(Some(&fx.eve), "run", &home, &format!("setsubjectat {t} for")).await;
        assert_consent_refusal(&out[0], fx, &format!("[{n}] unscoped, target {:?}", t.chars().take(24).collect::<String>()));
    }
    assert!(fx.attrs(&absent).is_empty() && fx.for_of(&hidden).await.is_none(), "[{n}] nothing created or written");
    let out = fx.run(Some(&fx.bob), "run", &home, &format!("setsubjectat {hidden} for")).await;
    let (code, msg) = split(&out[0]);
    assert!(code != "ok" && msg != CONSENT, "[{n}] control: a scoped caller is refused the hidden target for its own reason: {out:?}");
}

/// The object-grant and function-purity refusals come first.
async fn earlier_refusals_keep_their_reason(fx: &Fx, n: &str) {
    let home = seeded(fx, "g-home", ANON_RW).await;
    let out = fx.run(Some(&fx.eve), "nogrant", &home, "setsubject for").await;
    let (code, msg) = split(&out[0]);
    assert_eq!(code, "forbidden", "[{n}] {out:?}");
    assert_ne!(msg, CONSENT, "[{n}] a verb without the object grant is refused for the grant");
    let out = fx.run(Some(&fx.eve), "frun", &home, "setsubject for\nsetsubjectat x for").await;
    for l in &out {
        assert_eq!(split(l).0, "forbidden-side-effect", "[{n}] a function is refused as a function: {l}");
    }
}

/// An owner frame, and a frame composed below it, store the owner's subject for an unscoped invoker.
async fn runs_as_owner_needs_no_consent(fx: &Fx, n: &str) {
    let (home, other) = (seeded(fx, "o-home", ANON_RW).await, seeded(fx, "o-other", ANON_RW).await);
    let out = fx.run(Some(&fx.eve), "owner", &home, &format!("setsubject for\nsetsubjectat {other} for")).await;
    assert_eq!(out, ["ok", "ok"], "[{n}] {out:?}");
    assert_eq!(fx.for_of(&home).await.unwrap_or_default(), fx.alice_s, "[{n}] the owner's real subject, bound");
    assert_eq!(fx.for_of(&other).await.unwrap_or_default(), fx.alice_s, "[{n}] the owner's real subject, foreign");
    let below = seeded(fx, "o-below", ANON_RW).await;
    let out = fx.run(Some(&fx.eve), "ownerc", &below, &format!("call {below}:run setsubject for")).await;
    assert_eq!(out, ["ok"], "[{n}] below an owner frame: {out:?}");
    assert_eq!(fx.for_of(&below).await.unwrap_or_default(), fx.alice_s, "[{n}] a composed frame below the owner frame stores the owner's subject");
}

/// A hook frame (registrant eve, no scope) triggered by another unscoped caller (fay) stores eve's subject.
async fn hook_frame_needs_no_consent(fx: &Fx, n: &str) {
    let child = format!("{}/hk/child", fx.root);
    let probe = std::fs::read(root_path(PROBE_REL)).expect("probe");
    let q = format!("verb={}/hk/{{id}}:onCreate&kind=action&exec=public&object=allow&wall_ms=30000", fx.root);
    let r = fx.call("POST", &format!("modules?{q}"), Some(&fx.eve), Some("application/wasm"), probe).await;
    assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy the hook: {}", r.text);
    let body = format!(r#"{{"hook-ops":"setsubject for","$policy":{ANON_RW}}}"#);
    let r = fx.call("PUT", &child, Some(&fx.fay), Some("application/json"), body.into_bytes()).await;
    assert!(matches!(r.status, StatusCode::CREATED | StatusCode::NO_CONTENT), "[{n}] the unscoped write: {} {}", r.status, r.text);
    let v = fx.for_of(&child).await.unwrap_or_default();
    assert_eq!(v, fx.eve_s, "[{n}] the hook stores its registrant's subject (the hook ran: else the cell is vacuous)");
    assert_ne!(v, fx.fay_s, "[{n}] not the unscoped writer who fired it");
}

/// A delegated credential's scope never consents: on a verb the grantor does not own, the snapshot's
/// `identity:disclose` does not let a delegate store the grantor's subject.
async fn delegated_never_consents(fx: &Fx, n: &str) {
    let deleg = delegated_for_alice(fx, n).await;
    deploy_probe_as(fx, &fx.bob, "dbob", "").await;
    let home = seeded(fx, "d-home", ANON_RW).await;
    let r = fx.call("POST", &format!("{home}:scp"), Some(&deleg), None, b"go".to_vec()).await;
    assert!(r.text.contains("identity:disclose"), "[{n}] precondition: the delegated principal holds the scope: {}", r.text);
    let out = fx.run(Some(&deleg), "dbob", &home, "set note v\nsetsubject for\nsetsubjectat x for").await;
    assert_eq!(out[0], "ok", "[{n}] control: the delegated credential may write: {out:?}");
    assert_consent_refusal(&out[1], fx, &format!("[{n}] delegated"));
    assert_consent_refusal(&out[2], fx, &format!("[{n}] delegated, at"));
    assert!(fx.for_of(&home).await.is_none(), "[{n}] nothing stored");
}

/// A delegated credential minted by alice (grantor) for fay, plus the scope probe verb.
async fn delegated_for_alice(fx: &Fx, n: &str) -> String {
    let g = create(&fx.st, &fx.alice, &fx.fay_s, json!({"read_only": false})).await;
    let id = g["id"].as_str().expect("grant id").to_string();
    let r = ok(xchg(&fx.st, &id, &token(&fx.fay_s), ACCESS_TYPE).await);
    let deleg = r.json["access_token"].as_str().expect("access_token").to_string();
    let q = format!("verb={}/{{id}}:scp&kind=action&exec=public&lang=text/javascript&wall_ms=30000", fx.root);
    let r = fx.call("POST", &format!("modules?{q}"), Some(&fx.alice), Some("text/javascript"), b"function invoke(i){ return JSON.stringify(caller.scopes()); }".to_vec()).await;
    assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy the scope probe: {}", r.text);
    deleg
}

/// A delegated caller at the root of the grantor's own verb stores the grantor's subject: the grantor is the
/// verb's owner, so it tells her nothing new.
async fn delegated_root_own_verb(fx: &Fx, n: &str) {
    let deleg = delegated_for_alice(fx, n).await;
    let (home, other) = (seeded(fx, "dr-home", ANON_RW).await, seeded(fx, "dr-other", ANON_RW).await);
    let out = fx.run(Some(&deleg), "run", &home, &format!("setsubject for\nsetsubjectat {other} for")).await;
    assert_eq!(out, ["ok", "ok"], "[{n}] the grantor's own verb: {out:?}");
    assert_eq!(fx.for_of(&home).await.unwrap_or_default(), fx.alice_s, "[{n}] the grantor's subject, bound");
    assert_eq!(fx.for_of(&other).await.unwrap_or_default(), fx.alice_s, "[{n}] the grantor's subject, foreign");
}

/// A delegated caller of a runs_as=owner set-subject verb stores the owner's subject.
async fn delegated_runs_as_owner(fx: &Fx, n: &str) {
    let deleg = delegated_for_alice(fx, n).await;
    let (home, other) = (seeded(fx, "do-home", ANON_RW).await, seeded(fx, "do-other", ANON_RW).await);
    let out = fx.run(Some(&deleg), "owner", &home, &format!("setsubject for\nsetsubjectat {other} for")).await;
    assert_eq!(out, ["ok", "ok"], "[{n}] a delegated caller of a runs_as=owner verb: {out:?}");
    assert_eq!(fx.for_of(&home).await.unwrap_or_default(), fx.alice_s, "[{n}] the owner's subject, bound");
    assert_eq!(fx.for_of(&other).await.unwrap_or_default(), fx.alice_s, "[{n}] the owner's subject, foreign");
}

/// The anonymous caller's answer is the existing one: no subject to write.
async fn anonymous_unchanged(fx: &Fx, n: &str) {
    let home = seeded(fx, "an-home", ANON_RW).await;
    let out = fx.run(None, "run", &home, "setsubject for").await;
    let (code, msg) = split(&out[0]);
    assert_eq!(code, "forbidden", "[{n}] {out:?}");
    assert!(msg.contains("no subject"), "[{n}] the anonymous refusal is unchanged: {msg:?}");
    assert_ne!(msg, CONSENT, "[{n}] not the consent message");
}

async fn behaviour(process: bool) {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for atomic in [false, true] {
        for (n, fx) in lanes(&probe, &runner, process, Cfg { atomic, ..Cfg::default() }).await {
            // The cells that already hold run first, so a fixture fault in them shows before the first refusal cell fails.
            scoped_succeeds(&fx, &n).await;
            earlier_refusals_keep_their_reason(&fx, &n).await;
            runs_as_owner_needs_no_consent(&fx, &n).await;
            hook_frame_needs_no_consent(&fx, &n).await;
            anonymous_unchanged(&fx, &n).await;
            unscoped_refused(&fx, &n).await;
            unscoped_refusal_is_like_any_refused_write(&fx, &n).await;
            refusal_precedes_target_checks(&fx, &n).await;
            delegated_never_consents(&fx, &n).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_behaviour_in_process() {
    behaviour(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_behaviour_under_process_isolation() {
    behaviour(true).await;
}

/// A host that discloses real subjects needs no consent: the unscoped caller stores their real subject.
async fn disclosing(process: bool) {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for (n, fx) in lanes(&probe, &runner, process, Cfg { disclose: true, ..Cfg::default() }).await {
        let (home, other) = (seeded(&fx, "r-home", ANON_RW).await, seeded(&fx, "r-other", ANON_RW).await);
        let out = fx.run(Some(&fx.eve), "run", &home, &format!("setsubject for\nsetsubjectat {other} for")).await;
        assert_eq!(out, ["ok", "ok"], "[{n}] identity-real: {out:?}");
        assert_eq!(fx.for_of(&home).await.unwrap_or_default(), fx.eve_s, "[{n}] the real subject");
        assert_eq!(fx.for_of(&other).await.unwrap_or_default(), fx.eve_s, "[{n}] the real subject, foreign");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_not_needed_when_the_host_discloses_in_process() {
    disclosing(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_not_needed_when_the_host_discloses_under_process_isolation() {
    disclosing(true).await;
}


// ---- the exemption is "the frame is on an owner-rooted chain" -------------------------------

async fn deploy_probe_as(fx: &Fx, who: &str, verb: &str, extra: &str) {
    let probe = std::fs::read(root_path(PROBE_REL)).expect("probe");
    let q = format!("verb={}/{{id}}:{verb}&kind=action&exec=public&wall_ms=30000&object=allow{extra}", fx.root);
    let r = fx.call("POST", &format!("modules?{q}"), Some(who), Some("application/wasm"), probe).await;
    assert_eq!(r.status, StatusCode::CREATED, "deploy {verb}: {}", r.text);
}

/// An owner frame stores the owner's subject below it for the owner's own verb, and a third party's verb reached
/// by a *:bobrun pattern is refused before it runs (its owner is neither the lender nor chosen by her record).
async fn owner_frame_composing_verbs(fx: &Fx, n: &str) {
    deploy_probe_as(fx, &fx.alice, "ownerx", "&runs_as=owner&calls=*:run,*:bobrun").await;
    deploy_probe_as(fx, &fx.bob, "bobrun", "").await;
    let (own, third) = (seeded(fx, "x-own", ANON_RW).await, seeded(fx, "x-third", ANON_RW).await);
    let out = fx.run(Some(&fx.eve), "ownerx", &own, &format!("call {own}:run setsubject for")).await;
    assert_eq!(out, ["ok"], "[{n}] the owner's own verb below the owner frame: {out:?}");
    assert_eq!(fx.for_of(&own).await.unwrap_or_default(), fx.alice_s, "[{n}] the owner's subject");
    let out = fx.run(Some(&fx.eve), "ownerx", &third, &format!("call {third}:bobrun setsubject for\ncall {third}:bobrun setsubjectat {own} for")).await;
    assert_eq!(out.len(), 2, "[{n}] {out:?}");
    for l in &out {
        assert_reach_refusal(l, fx, &format!("[{n}] a third party's verb reached by a pattern below an owner frame"));
    }
    assert!(fx.for_of(&third).await.is_none(), "[{n}] nothing stored for the third party's verb");
    assert_eq!(fx.for_of(&own).await.unwrap_or_default(), fx.alice_s, "[{n}] and the foreign write did not overwrite");
}

/// The same third-party verb reached by an exact edge alice's record named (pinned at her write) runs, so the
/// consent check still decides: a frame running another owner's verb needs the scope even below an owner frame.
async fn pinned_edge_keeps_consent(fx: &Fx, n: &str) {
    deploy_probe_as(fx, &fx.bob, "bobrun", "").await;
    let third = seeded(fx, "pe-third", ANON_RW).await;
    deploy_probe_as(fx, &fx.alice, "ownerp", &format!("&runs_as=owner&calls={third}:bobrun")).await;
    let out = fx.run(Some(&fx.eve), "ownerp", &third, &format!("call {third}:bobrun setsubject for")).await;
    assert_eq!(out.len(), 1, "[{n}] {out:?}");
    assert_consent_refusal(&out[0], fx, &format!("[{n}] a pinned third-party verb below an owner frame (it ran: else the cell is vacuous)"));
    assert!(fx.for_of(&third).await.is_none(), "[{n}] nothing stored for the third party's verb");
}

/// After composing a runs_as=owner verb, the caller's own frame is still the unscoped caller.
async fn caller_after_owner_compose_refused(fx: &Fx, n: &str) {
    deploy_probe_as(fx, &fx.alice, "seqc", "&calls=*:owner").await;
    let p = seeded(fx, "q-home", ANON_RW).await;
    let out = fx.run(Some(&fx.eve), "seqc", &p, &format!("call {p}:owner setsubject for\nsetsubject for\nsetsubjectat {p} for")).await;
    assert_eq!(out.len(), 3, "[{n}] {out:?}");
    assert_eq!(out[0], "ok", "[{n}] precondition: the owner frame stored the owner's subject: {out:?}");
    assert_consent_refusal(&out[1], fx, &format!("[{n}] after an owner compose"));
    assert_consent_refusal(&out[2], fx, &format!("[{n}] after an owner compose, at"));
    assert_eq!(fx.for_of(&p).await.unwrap_or_default(), fx.alice_s, "[{n}] only the owner frame's subject is stored");
}

/// After a hook fires mid-frame, the caller's own frame is still the unscoped caller.
async fn caller_after_hook_refused(fx: &Fx, n: &str) {
    let p = seeded(fx, "hq-home", ANON_RW).await;
    let m = fx.mark(&p).await;
    let out = fx.run(Some(&fx.eve), "run", &p, "set note v1\nsetsubject for\nset note2 v2\nsetsubject for").await;
    assert_eq!(out.len(), 4, "[{n}] {out:?}");
    assert_consent_refusal(&out[1], fx, &format!("[{n}] after a hook"));
    assert_consent_refusal(&out[3], fx, &format!("[{n}] after a second hook"));
    assert!(fx.mark(&p).await.1 .1 > m.1 .1, "[{n}] the onChange hook fired (else the cell proves nothing about hooks)");
    assert!(fx.for_of(&p).await.is_none(), "[{n}] nothing stored");
}

/// A caller with no scope may store their own subject through a verb they own; another unscoped caller may not.
async fn own_verb_needs_no_consent(fx: &Fx, n: &str) {
    deploy_probe_as(fx, &fx.eve, "evrun", "").await;
    let (home, other) = (seeded(fx, "w-home", ANON_RW).await, seeded(fx, "w-other", ANON_RW).await);
    let ops = format!("setsubject for\nsetsubjectat {other} for");
    let out = fx.run(Some(&fx.fay), "evrun", &home, &ops).await;
    assert_eq!(out.len(), 2, "[{n}] {out:?}");
    for l in &out {
        assert_consent_refusal(l, fx, &format!("[{n}] another unscoped caller on eve's verb"));
    }
    assert!(fx.for_of(&home).await.is_none() && fx.for_of(&other).await.is_none(), "[{n}] nothing stored for fay");
    let out = fx.run(Some(&fx.eve), "evrun", &home, &ops).await;
    assert_eq!(out, ["ok", "ok"], "[{n}] the owner invoking their own verb: {out:?}");
    assert_eq!(fx.for_of(&home).await.unwrap_or_default(), fx.eve_s, "[{n}] eve's own subject, bound");
    assert_eq!(fx.for_of(&other).await.unwrap_or_default(), fx.eve_s, "[{n}] eve's own subject, foreign");
}

/// A third party's verb composing the owner's verb does not put the owner's verb on an owner-rooted chain: the
/// caller is the owner of the composed verb, but Bob's frame above it chose the route and input.
async fn third_party_steers_owner_verb(fx: &Fx, n: &str) {
    deploy_probe_as(fx, &fx.eve, "evadd", "").await;
    deploy_probe_as(fx, &fx.bob, "bprox", "&calls=*:evadd").await;
    let (p, tgt) = (seeded(fx, "st-home", ANON_RW).await, seeded(fx, "st-target", ANON_RW).await);
    let ops = format!("call {p}:evadd setsubject for\ncall {p}:evadd setsubjectat {tgt} for");
    let out = fx.run(Some(&fx.eve), "bprox", &p, &ops).await;
    assert_eq!(out.len(), 2, "[{n}] the proxy ran and composed (else the cell is vacuous): {out:?}");
    for l in &out {
        assert_consent_refusal(l, fx, &format!("[{n}] eve's own verb below bob's frame"));
    }
    assert!(fx.for_of(&p).await.is_none() && fx.for_of(&tgt).await.is_none(), "[{n}] nothing stored for bob's chosen targets");
}

/// Control: an owner-rooted chain (eve's own verb composing eve's own verb) stores eve's subject.
async fn owner_chain_stores(fx: &Fx, n: &str) {
    deploy_probe_as(fx, &fx.eve, "evadd", "").await;
    deploy_probe_as(fx, &fx.eve, "evtop", "&calls=*:evadd").await;
    let (p, tgt) = (seeded(fx, "oc-home", ANON_RW).await, seeded(fx, "oc-target", ANON_RW).await);
    let ops = format!("call {p}:evadd setsubject for\ncall {p}:evadd setsubjectat {tgt} for");
    let out = fx.run(Some(&fx.eve), "evtop", &p, &ops).await;
    assert_eq!(out, ["ok", "ok"], "[{n}] {out:?}");
    assert_eq!(fx.for_of(&p).await.unwrap_or_default(), fx.eve_s, "[{n}] eve's own subject, bound");
    assert_eq!(fx.for_of(&tgt).await.unwrap_or_default(), fx.eve_s, "[{n}] eve's own subject, foreign");
}

async fn exemption(process: bool, cell: &str) {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for atomic in [false, true] {
        for (n, fx) in lanes(&probe, &runner, process, Cfg { atomic, ..Cfg::default() }).await {
            match cell {
                "hook" => caller_after_hook_refused(&fx, &n).await,
                "compose" => caller_after_owner_compose_refused(&fx, &n).await,
                "own" => own_verb_needs_no_consent(&fx, &n).await,
                "steer" => third_party_steers_owner_verb(&fx, &n).await,
                "chain" => owner_chain_stores(&fx, &n).await,
                "pinned" => pinned_edge_keeps_consent(&fx, &n).await,
                "deleg_runs_as_owner" => delegated_runs_as_owner(&fx, &n).await,
                "deleg_root_own" => delegated_root_own_verb(&fx, &n).await,
                _ => owner_frame_composing_verbs(&fx, &n).await,
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_a_caller_after_a_hook_is_still_refused_in_process() {
    exemption(false, "hook").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_a_caller_after_a_hook_is_still_refused_under_process_isolation() {
    exemption(true, "hook").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_a_caller_after_an_owner_compose_is_still_refused_in_process() {
    exemption(false, "compose").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_a_caller_after_an_owner_compose_is_still_refused_under_process_isolation() {
    exemption(true, "compose").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_a_caller_may_store_through_their_own_verb_in_process() {
    exemption(false, "own").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_a_caller_may_store_through_their_own_verb_under_process_isolation() {
    exemption(true, "own").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_an_owner_frame_is_refused_a_third_partys_verb_in_process() {
    exemption(false, "owner_frame").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_an_owner_frame_is_refused_a_third_partys_verb_under_process_isolation() {
    exemption(true, "owner_frame").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_a_pinned_edge_to_a_third_partys_verb_still_needs_consent_in_process() {
    exemption(false, "pinned").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_a_pinned_edge_to_a_third_partys_verb_still_needs_consent_under_process_isolation() {
    exemption(true, "pinned").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_a_third_partys_verb_above_the_owners_verb_cannot_steer_it_in_process() {
    exemption(false, "steer").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_a_third_partys_verb_above_the_owners_verb_cannot_steer_it_under_process_isolation() {
    exemption(true, "steer").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_an_owner_rooted_chain_stores_the_owners_subject_in_process() {
    exemption(false, "chain").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_an_owner_rooted_chain_stores_the_owners_subject_under_process_isolation() {
    exemption(true, "chain").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_a_delegated_caller_of_a_runs_as_owner_verb_stores_the_owners_subject_in_process() {
    exemption(false, "deleg_runs_as_owner").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_a_delegated_caller_of_a_runs_as_owner_verb_stores_the_owners_subject_under_process_isolation() {
    exemption(true, "deleg_runs_as_owner").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_a_delegated_caller_of_the_grantors_own_verb_stores_the_grantors_subject_in_process() {
    exemption(false, "deleg_root_own").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_a_delegated_caller_of_the_grantors_own_verb_stores_the_grantors_subject_under_process_isolation() {
    exemption(true, "deleg_root_own").await;
}

// ---- JavaScript and Python -----------------------------------------------------------------------

const JS_BOTH: &str = "function invoke(i){ var o=[]; try { obj.setSubject('for'); o.push('ok'); } catch(e){ o.push('ERR:'+String(e && e.message)); } try { obj.setSubjectAt(i, 'for'); o.push('ok'); } catch(e){ o.push('ERR:'+String(e && e.message)); } return o.join('\\n'); }";
const PY_BOTH: &str = "def invoke(i):\n    o = []\n    try:\n        obj.set_subject('for')\n        o.append('ok')\n    except Exception as e:\n        o.append('ERR:' + str(e))\n    try:\n        obj.set_subject_at(i, 'for')\n        o.append('ok')\n    except Exception as e:\n        o.append('ERR:' + str(e))\n    return '\\n'.join(o)\n";

async fn javascript_and_python(process: bool) {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    let py = root_path(PY_REL);
    let have_py = py.exists();
    for atomic in [false, true] {
        for (n, fx) in lanes(&probe, &runner, process, Cfg { atomic, ..Cfg::default() }).await {
            if have_py {
                crate::bootstrap::bootstrap_py_runner(&fx.st, py.to_str().expect("utf8"));
            }
            for (lang, ct, src) in [("js", "text/javascript", JS_BOTH), ("py", "text/x-python", PY_BOTH)] {
                if lang == "py" && !have_py {
                    continue;
                }
                let q = format!("verb={}/{{id}}:{lang}c&kind=action&exec=public&object=allow&wall_ms=30000&lang={ct}", fx.root);
                let r = fx.call("POST", &format!("modules?{q}"), Some(&fx.alice), Some(ct), src.as_bytes().to_vec()).await;
                assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy {lang}: {}", r.text);
                let (home, other) = (seeded(&fx, &format!("{lang}-home"), ANON_RW).await, seeded(&fx, &format!("{lang}-other"), ANON_RW).await);
                let r = fx.call("POST", &format!("{home}:{lang}c"), Some(&fx.eve), None, other.clone().into_bytes()).await;
                assert_eq!(r.status, StatusCode::OK, "[{n}] {lang}: {}", r.text);
                let lines: Vec<&str> = r.text.trim_matches('"').lines().collect();
                assert_eq!(lines.len(), 2, "[{n}] {lang}: {}", r.text);
                for l in lines {
                    assert!(l.starts_with("ERR:") && l.contains("forbidden") && l.contains(CONSENT), "[{n}] {lang} unscoped: {l}");
                }
                assert!(fx.for_of(&home).await.is_none() && fx.for_of(&other).await.is_none(), "[{n}] {lang}: nothing stored");
                let r = fx.call("POST", &format!("{home}:{lang}c"), Some(&fx.bob), None, other.clone().into_bytes()).await;
                assert_eq!(r.text.trim_matches('"').lines().collect::<Vec<_>>().join(" "), "ok ok", "[{n}] {lang} scoped: {}", r.text);
                assert_eq!(fx.for_of(&home).await.unwrap_or_default(), fx.bob_s, "[{n}] {lang}: the real subject");
                assert_eq!(fx.for_of(&other).await.unwrap_or_default(), fx.bob_s, "[{n}] {lang}: the real subject, foreign");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_javascript_and_python() {
    javascript_and_python(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_javascript_and_python_under_process_isolation() {
    javascript_and_python(true).await;
}

/// Python and JavaScript verbs owned by the caller store their own subject without the scope, under isolation too.
async fn scripted_own_verb(process: bool, only: &str) {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    let py = root_path(PY_REL);
    for (n, fx) in lanes(&probe, &runner, process, Cfg::default()).await {
        if py.exists() {
            crate::bootstrap::bootstrap_py_runner(&fx.st, py.to_str().expect("utf8"));
        }
        for (lang, ct, src) in [("js", "text/javascript", JS_BOTH), ("py", "text/x-python", PY_BOTH)] {
            if lang != only || (lang == "py" && !py.exists()) {
                continue;
            }
            let q = format!("verb={}/{{id}}:{lang}own&kind=action&exec=public&object=allow&wall_ms=30000&lang={ct}", fx.root);
            let r = fx.call("POST", &format!("modules?{q}"), Some(&fx.eve), Some(ct), src.as_bytes().to_vec()).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy {lang}: {}", r.text);
            let (home, other) = (seeded(&fx, &format!("{lang}-ohome"), ANON_RW).await, seeded(&fx, &format!("{lang}-oother"), ANON_RW).await);
            let r = fx.call("POST", &format!("{home}:{lang}own"), Some(&fx.fay), None, other.clone().into_bytes()).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] {lang} fay: {}", r.text);
            let lines: Vec<&str> = r.text.trim_matches('"').lines().collect();
            assert_eq!(lines.len(), 2, "[{n}] {lang} fay got one line per op: {}", r.text);
            for l in lines {
                assert!(l.starts_with("ERR:") && l.contains(CONSENT), "[{n}] {lang} another unscoped caller: {l}");
            }
            assert!(fx.for_of(&home).await.is_none(), "[{n}] {lang}: nothing stored for fay");
            let r = fx.call("POST", &format!("{home}:{lang}own"), Some(&fx.eve), None, other.clone().into_bytes()).await;
            assert_eq!(r.text.trim_matches('"').lines().collect::<Vec<_>>().join(" "), "ok ok", "[{n}] {lang} owner: {}", r.text);
            assert_eq!(fx.for_of(&home).await.unwrap_or_default(), fx.eve_s, "[{n}] {lang}: the owner's own subject");
            assert_eq!(fx.for_of(&other).await.unwrap_or_default(), fx.eve_s, "[{n}] {lang}: the owner's own subject, foreign");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_js_own_verb_in_process() {
    scripted_own_verb(false, "js").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_js_own_verb_under_process_isolation() {
    scripted_own_verb(true, "js").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_py_own_verb_in_process() {
    scripted_own_verb(false, "py").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_subject_consent_py_own_verb_under_process_isolation() {
    scripted_own_verb(true, "py").await;
}
