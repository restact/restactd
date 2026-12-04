//! Grant exchange: encoding, replies, subject check, the 900 s cap, save-before-use, the single
//! retry, the lock across two refreshers, the plaintext rule, create/redeem and remove.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod grant_support;

use grant_support::*;
use restact::grant::{
    create_and_redeem, refuse_env_token, remove, revoke, CreateOpts, FileStore, GrantError,
    GrantRecord, GrantSession, Lock, Revoked, Secret, SecretStore, StoreKind, TOKEN_CAP_SECS,
};
use restact::testing::bounded;
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn rec(url: &str) -> GrantRecord {
    GrantRecord::parse(&record_toml(url, SECRET0)).unwrap()
}

/// A config dir holding a stored grant for context "agent", and a session on it.
fn session(d: &Dir, url: &str) -> GrantSession<FileStore> {
    let s = FileStore::new(&d.config());
    s.save("agent", &rec(url)).unwrap();
    GrantSession::new(s, "agent", url, false)
}

fn on_disk(d: &Dir) -> GrantRecord {
    FileStore::new(&d.config()).load("agent").unwrap().unwrap()
}

// ---- the exchange request -------------------------------------------------------------------------

#[tokio::test]
async fn the_exchange_is_a_form_post_with_the_secret_and_no_authorization_header() {
    let h = grant_host(900).await;
    let d = Dir::new("enc");
    let t = bounded(session(&d, &h.url()).token()).await.unwrap();
    assert_eq!(t.value.expose(), "access-token-1-do-not-leak");
    let ex = h.exchange_requests();
    assert_eq!(ex.len(), 1);
    assert_eq!(ex[0].header("authorization"), None);
    let f = form(&ex[0].body);
    let get = |k: &str| f.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    assert_eq!(get("grant_type"), Some("urn:ietf:params:oauth:grant-type:token-exchange"));
    assert_eq!(get("subject_token"), Some(GRANT_ID));
    assert_eq!(get("subject_token_type"), Some("urn:restact:params:oauth:token-type:grant"));
    assert_eq!(get("actor_token"), Some(SECRET0));
    assert_eq!(get("actor_token_type"), Some("urn:restact:params:oauth:token-type:grant-secret"));
    assert_eq!(h.errors(), Vec::<String>::new());
}

#[tokio::test]
async fn the_rotated_secret_is_on_disk_when_the_token_is_returned() {
    let h = grant_host(900).await;
    let d = Dir::new("rotate");
    bounded(session(&d, &h.url()).token()).await.unwrap();
    assert_eq!(on_disk(&d).secret.unwrap().expose(), "grant-secret-1-do-not-leak");
    let fm = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(d.grant_file("agent")).unwrap().permissions());
    assert_eq!(fm & 0o777, 0o600);
}

#[tokio::test]
async fn a_token_with_time_left_is_reused_and_a_short_one_is_exchanged_again() {
    let h = grant_host(900).await;
    let d = Dir::new("reuse");
    let s = session(&d, &h.url());
    let a = bounded(s.token()).await.unwrap();
    let b = bounded(s.token()).await.unwrap();
    assert_eq!(a.value, b.value);
    assert_eq!(h.exchange_requests().len(), 1);

    let h2 = grant_host(2).await;
    let d2 = Dir::new("short");
    let s2 = session(&d2, &h2.url());
    let a = bounded(s2.token()).await.unwrap();
    let b = bounded(s2.token()).await.unwrap();
    assert_ne!(a.value, b.value);
    assert_eq!(h2.exchange_requests().len(), 2, "under 60 s left means a new exchange");
    assert_eq!(h2.errors(), Vec::<String>::new());
}

#[tokio::test]
async fn refresh_exchanges_even_when_the_cached_token_is_fresh() {
    let h = grant_host(900).await;
    let d = Dir::new("force");
    let s = session(&d, &h.url());
    let a = bounded(s.token()).await.unwrap();
    let b = bounded(s.refresh()).await.unwrap();
    assert_ne!(a.value, b.value);
    assert_eq!(h.exchange_requests().len(), 2);
}

#[tokio::test]
async fn concurrent_failures_on_one_token_make_one_exchange_and_share_its_result() {
    let h = grant_host(900).await;
    let d = Dir::new("after401");
    let s = Arc::new(session(&d, &h.url()));
    let failed = bounded(s.token()).await.unwrap().value.expose().to_string();
    let mut tasks = Vec::new();
    for _ in 0..4 {
        let (s, failed) = (s.clone(), failed.clone());
        tasks.push(tokio::spawn(async move { s.refresh_after(&failed).await.unwrap().value.expose().to_string() }));
    }
    let mut got = Vec::new();
    for t in tasks {
        got.push(bounded(t).await.unwrap());
    }
    assert!(got.iter().all(|t| *t != failed && *t == got[0]), "{got:?}");
    assert_eq!(h.exchange_requests().len(), 2, "one for the first token, one shared renewal");
}

#[tokio::test]
async fn a_token_is_never_kept_longer_than_900_seconds() {
    let h = grant_host(86_400).await;
    let d = Dir::new("cap");
    let s = session(&d, &h.url());
    let a = bounded(s.token()).await.unwrap();
    assert!(a.expires_in <= TOKEN_CAP_SECS, "{}", a.expires_in);
    assert!(a.expires_in > 800, "{}", a.expires_in);
}

// ---- replies ----------------------------------------------------------------------------------------

#[tokio::test]
async fn invalid_grant_ends_the_grant_on_disk_and_later_calls_fail_without_a_request() {
    let h = grant_host(900).await;
    h.with(|s| s.revoked = true);
    let d = Dir::new("ended");
    let s = session(&d, &h.url());
    let e = bounded(s.token()).await.unwrap_err();
    assert!(matches!(e, GrantError::Ended { .. }), "{e:?}");
    assert_eq!(e.exit_code(), 4);
    assert!(on_disk(&d).ended);
    let before = h.requests().len();
    let e = bounded(s.token()).await.unwrap_err();
    assert_eq!(
        e.to_string(),
        "the grant for context agent has ended; run `restact grant create agent` again"
    );
    // A fresh process sees the same: the state is on disk, not in memory.
    let s2 = GrantSession::new(FileStore::new(&d.config()), "agent", &h.url(), false);
    let e = bounded(s2.token()).await.unwrap_err();
    assert!(e.to_string().contains("has ended"), "{e}");
    assert_eq!(h.requests().len(), before, "an ended grant must not reach the host again");
}

#[tokio::test]
async fn too_many_requests_and_server_errors_do_not_end_the_grant_or_retry() {
    for (code, exit) in [(429u16, 1u8), (500, 1), (503, 1)] {
        let h = grant_host(900).await;
        h.with(|s| s.script.push_back(Script::Reply(code, json!({"status": code}))));
        let d = Dir::new("status");
        let s = session(&d, &h.url());
        let e = bounded(s.token()).await.unwrap_err();
        assert_eq!(e.exit_code(), exit, "{code}: {e}");
        assert!(!matches!(e, GrantError::Ended { .. }), "{code}: {e:?}");
        assert_eq!(h.exchange_requests().len(), 1, "{code}: only a transport error is retried");
        let r = on_disk(&d);
        assert!(!r.ended, "{code}");
        assert_eq!(r.secret.unwrap().expose(), SECRET0, "{code}: the secret is unchanged");
    }
}

#[tokio::test]
async fn a_reply_about_another_subject_is_refused_and_its_token_never_returned() {
    let h = grant_host(900).await;
    h.with(|s| s.reply_subject = "mallory".into());
    let d = Dir::new("subject");
    let s = session(&d, &h.url());
    let e = bounded(s.token()).await.unwrap_err();
    assert!(matches!(e, GrantError::SubjectMismatch), "{e:?}");
    assert!(!e.to_string().contains("access-token"), "{e}");
    // The host already retired the secret that was presented, so the grant is over.
    let r = on_disk(&d);
    assert!(r.ended && r.secret.is_none(), "{r:?}");
    let before = h.requests().len();
    let e = bounded(s.token()).await.unwrap_err();
    assert_eq!(e.exit_code(), 4, "{e}");
    assert_eq!(h.requests().len(), before, "an ended grant must not reach the host again");
}

#[tokio::test]
async fn a_reply_that_carries_a_rotated_secret_saves_it_before_any_other_check() {
    // No access token: the reply is unusable, but the old secret is spent.
    let h = grant_host(900).await;
    h.with(|s| s.script.push_back(Script::Reply(200, json!({"subject": SUBJECT, "grant_secret": "rotated-secret-xyz"}))));
    let d = Dir::new("rotated-no-token");
    let e = bounded(session(&d, &h.url()).token()).await.unwrap_err();
    assert!(!matches!(e, GrantError::SubjectMismatch), "{e:?}");
    assert_eq!(on_disk(&d).secret.unwrap().expose(), "rotated-secret-xyz");

    // A wrong subject ends the grant, and the secret it carried is not kept.
    let h = grant_host(900).await;
    h.with(|s| {
        s.script.push_back(Script::Reply(
            200,
            json!({"subject": "mallory", "access_token": "t", "grant_secret": "rotated-secret-abc"}),
        ))
    });
    let d = Dir::new("rotated-mismatch");
    let e = bounded(session(&d, &h.url()).token()).await.unwrap_err();
    assert!(matches!(e, GrantError::SubjectMismatch), "{e:?}");
    let r = on_disk(&d);
    assert!(r.ended && r.secret.is_none(), "{r:?}");
}

// ---- save before use ---------------------------------------------------------------------------------

struct FailingSave {
    inner: FileStore,
    armed: Arc<AtomicBool>,
}

impl SecretStore for FailingSave {
    fn load(&self, c: &str) -> Result<Option<GrantRecord>, GrantError> {
        self.inner.load(c)
    }
    fn save(&self, c: &str, r: &GrantRecord) -> Result<(), GrantError> {
        if self.armed.load(Ordering::SeqCst) {
            return Err(GrantError::Store("disk full".into()));
        }
        self.inner.save(c, r)
    }
    fn delete(&self, c: &str) -> Result<(), GrantError> {
        self.inner.delete(c)
    }
    fn lock(&self, c: &str, w: Duration) -> Result<Lock, GrantError> {
        self.inner.lock(c, w)
    }
}

#[tokio::test]
async fn a_token_is_never_returned_when_the_new_secret_could_not_be_saved() {
    let h = grant_host(900).await;
    let d = Dir::new("savefail");
    let inner = FileStore::new(&d.config());
    inner.save("agent", &rec(&h.url())).unwrap();
    let store = FailingSave { inner, armed: Arc::new(AtomicBool::new(true)) };
    let s = GrantSession::new(store, "agent", &h.url(), false);
    let e = bounded(s.token()).await.unwrap_err();
    assert!(matches!(e, GrantError::Store(_)), "{e:?}");
    assert_eq!(e.exit_code(), 2);
    assert!(!e.to_string().contains("access-token") && !e.to_string().contains("grant-secret-1"), "{e}");
    // The exchange was spent, so the grant is stranded; the disk still holds the old secret.
    assert_eq!(on_disk(&d).secret.unwrap().expose(), SECRET0);
}

// ---- macOS keeps no grant until the Keychain store exists ------------------------------------------------------

#[test]
fn the_file_store_is_refused_on_macos_with_exit_3_and_only_there() {
    let e = restact::grant::refuse_without_keychain(true).unwrap_err();
    assert_eq!(e.exit_code(), 3, "{e}");
    assert!(e.to_string().contains("Keychain"), "{e}");
    assert!(restact::grant::refuse_without_keychain(false).is_ok());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn on_macos_a_session_refuses_before_any_request() {
    let h = grant_host(900).await;
    let d = Dir::new("macos-session");
    let e = bounded(session(&d, &h.url()).token()).await.unwrap_err();
    assert_eq!(e.exit_code(), 3, "{e}");
    assert!(h.requests().is_empty());
}

// ---- removal and the lock ------------------------------------------------------------------------------------

struct SlowSave {
    inner: FileStore,
}

impl SecretStore for SlowSave {
    fn load(&self, c: &str) -> Result<Option<GrantRecord>, GrantError> {
        self.inner.load(c)
    }
    fn save(&self, c: &str, r: &GrantRecord) -> Result<(), GrantError> {
        std::thread::sleep(Duration::from_millis(300));
        self.inner.save(c, r)
    }
    fn delete(&self, c: &str) -> Result<(), GrantError> {
        self.inner.delete(c)
    }
    fn lock(&self, c: &str, w: Duration) -> Result<Lock, GrantError> {
        self.inner.lock(c, w)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_during_a_refresh_leaves_no_record_behind() {
    let h = grant_host(900).await;
    let d = Dir::new("delrace");
    let inner = FileStore::new(&d.config());
    inner.save("agent", &rec(&h.url())).unwrap();
    let s = GrantSession::new(SlowSave { inner: inner.clone() }, "agent", &h.url(), false);
    let refresh = tokio::spawn(async move { s.token().await.map(|_| ()) });
    // The refresh holds the lock while its save sleeps; the delete comes in the middle.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let del = tokio::task::spawn_blocking(move || inner.delete("agent"));
    let refreshed = refresh.await.unwrap();
    del.await.unwrap().unwrap();
    assert!(refreshed.is_ok(), "{refreshed:?}");
    assert!(!d.grant_file("agent").exists(), "the refresh wrote the record back after the delete");
    // A later refresh finds nothing and says so, rather than writing a record.
    let s = GrantSession::new(FileStore::new(&d.config()), "agent", &h.url(), false);
    assert!(bounded(s.token()).await.is_err());
    assert!(!d.grant_file("agent").exists());
}

// ---- transport errors -----------------------------------------------------------------------------------

#[tokio::test]
async fn one_transport_error_is_retried_once_with_the_same_secret() {
    let h = grant_host(900).await;
    h.with(|s| s.script.push_back(Script::Drop));
    let d = Dir::new("retry1");
    let t = bounded(session(&d, &h.url()).token()).await.unwrap();
    assert_eq!(t.value.expose(), "access-token-1-do-not-leak");
    let ex = h.exchange_requests();
    assert_eq!(ex.len(), 2);
    let secret = |r: &restact::testing::CapturedRequest| {
        form(&r.body).into_iter().find(|(k, _)| k == "actor_token").unwrap().1
    };
    assert_eq!(secret(&ex[0]), secret(&ex[1]), "the retry presents the same secret");
}

#[tokio::test]
async fn a_second_transport_error_is_final_and_there_is_no_third_request() {
    let h = grant_host(900).await;
    h.with(|s| {
        s.script.push_back(Script::Drop);
        s.script.push_back(Script::Drop);
    });
    let d = Dir::new("retry2");
    let e = bounded(session(&d, &h.url()).token()).await.unwrap_err();
    assert!(matches!(e, GrantError::Transport(_)), "{e:?}");
    assert_eq!(e.exit_code(), 5);
    assert_eq!(h.exchange_requests().len(), 2);
    assert!(!on_disk(&d).ended, "a lost reply is not an ended grant");
}

// ---- the lock -------------------------------------------------------------------------------------------

#[test]
fn two_refreshers_on_one_file_never_present_a_retired_secret() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let h = rt.block_on(grant_host(2));
    let d = Dir::new("race");
    let url = h.url();
    FileStore::new(&d.config()).save("agent", &rec(&url)).unwrap();
    let config = d.config();
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let threads: Vec<_> = (0..2)
        .map(|_| {
            let (config, url, barrier) = (config.clone(), url.clone(), barrier.clone());
            std::thread::spawn(move || {
                let rt = tokio::runtime::Runtime::new().unwrap();
                let s = GrantSession::new(FileStore::new(&config), "agent", &url, false);
                barrier.wait();
                for i in 0..6 {
                    let t = rt.block_on(bounded(s.token()));
                    assert!(t.is_ok(), "iteration {i}: {:?}", t.err());
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert!(!h.with(|s| s.revoked), "a retired secret was presented, which revokes the grant");
    assert_eq!(h.errors(), Vec::<String>::new());
    assert_eq!(h.exchange_requests().len(), 12);
    let last = h.with(|s| s.secret.clone());
    assert_eq!(on_disk(&d).secret.unwrap().expose(), last);
}

// ---- the plaintext rule ------------------------------------------------------------------------------------

#[tokio::test]
async fn the_secret_does_not_go_over_plain_http_to_another_host() {
    let d = Dir::new("plain");
    let s = FileStore::new(&d.config());
    let url = "http://grant-test.invalid:9";
    s.save("agent", &rec(url)).unwrap();
    let e = bounded(GrantSession::new(s, "agent", url, false).token()).await.unwrap_err();
    assert!(matches!(e, GrantError::Plaintext(_)), "{e:?}");
    assert_eq!(e.exit_code(), 2);
    assert!(e.to_string().contains("plain http"), "{e}");
    assert!(!e.to_string().contains(SECRET0));
    // allow-plaintext lifts it: the attempt is then a transport error, not a refusal.
    let s = FileStore::new(&d.config());
    let e = bounded(GrantSession::new(s, "agent", url, true).token()).await.unwrap_err();
    assert!(matches!(e, GrantError::Transport(_)), "{e:?}");
}

// ---- output ---------------------------------------------------------------------------------------------------

#[tokio::test]
async fn no_error_or_debug_output_carries_a_secret_or_a_token() {
    let h = grant_host(900).await;
    let d = Dir::new("noleak");
    let s = session(&d, &h.url());
    let t = bounded(s.token()).await.unwrap();
    let shown = format!("{s:?} {t:?}");
    for leak in ["access-token-1", SECRET0, "grant-secret-1"] {
        assert!(!shown.contains(leak), "Debug shows {leak}: {shown}");
    }
    for script in [Script::Reply(400, json!({"detail": SECRET0})), Script::Reply(500, json!({}))] {
        h.with(|st| st.script.push_back(script));
        let e = bounded(s.refresh()).await.unwrap_err().to_string();
        assert!(!e.contains(SECRET0) && !e.contains("grant-secret-1"), "{e}");
    }
}

// ---- RESTACT_TOKEN -----------------------------------------------------------------------------------------------

#[test]
fn an_env_token_on_a_grant_context_is_refused_with_exit_2() {
    let e = refuse_env_token("agent", Some("full-authority-token")).unwrap_err();
    assert_eq!(e.exit_code(), 2);
    let m = e.to_string();
    assert!(m.contains("RESTACT_TOKEN") && m.contains("grant context") && m.contains("agent"), "{m}");
    assert!(!m.contains("full-authority-token"));
    refuse_env_token("agent", None).unwrap();
    refuse_env_token("agent", Some("")).unwrap();
}

// ---- create and redeem ------------------------------------------------------------------------------------------

fn opts(write: bool, ttl: Option<u64>) -> CreateOpts {
    CreateOpts { label: "my agent".into(), write, ttl_secs: ttl }
}

#[tokio::test]
async fn create_posts_a_pkce_client_with_the_users_bearer_then_redeems_with_none() {
    let h = grant_host(900).await;
    let r = bounded(create_and_redeem(&h.url(), USER_TOKEN, &opts(false, None), false)).await.unwrap();
    let reqs = h.requests();
    let paths: Vec<_> = reqs.iter().map(|r| format!("{} {}", r.method, r.path)).collect();
    assert_eq!(
        paths,
        ["GET /.well-known/restact", "POST /v1/tokens/grants", "POST /v1/tokens/grants/redeem"]
    );
    let create: serde_json::Value = serde_json::from_slice(&reqs[1].body).unwrap();
    assert_eq!(reqs[1].header("authorization"), Some(format!("Bearer {USER_TOKEN}").as_str()));
    assert_eq!(create["client"]["label"], "my agent");
    assert_eq!(create["client"]["code_challenge_method"], "S256");
    assert_eq!(create["read_only"], true, "read-only unless --write, stated explicitly");
    assert!(create.get("ttl_seconds").is_none());
    assert_eq!(reqs[2].header("authorization"), None);
    assert_eq!(h.errors(), Vec::<String>::new(), "the verifier must match the challenge");
    assert_eq!(r.grant_id, GRANT_ID);
    assert_eq!(r.actor, ACTOR);
    assert_eq!(r.subject, SUBJECT);
    assert!(r.read_only);
    assert_eq!(r.store, StoreKind::File);
    assert_eq!(r.secret.as_ref().map(Secret::expose), Some(SECRET0));
    assert_eq!(r.url, h.url());
    assert!(r.expires_at > now() + 3000);
}

#[tokio::test]
async fn write_and_ttl_reach_the_create_body() {
    let h = grant_host(900).await;
    let r = bounded(create_and_redeem(&h.url(), USER_TOKEN, &opts(true, Some(7200)), false)).await.unwrap();
    let create: serde_json::Value = serde_json::from_slice(&h.to("POST", "/v1/tokens/grants")[0].body).unwrap();
    assert_eq!(create["read_only"], false);
    assert_eq!(create["ttl_seconds"], 7200);
    assert!(!r.read_only);
    assert!(r.expires_at > now() + 7000);
}

#[tokio::test]
async fn a_host_without_client_actors_is_exit_3_and_nothing_is_created() {
    let h = grant_host(900).await;
    h.with(|s| s.features = vec!["delegated-tokens".into()]);
    let e = bounded(create_and_redeem(&h.url(), USER_TOKEN, &opts(false, None), false)).await.unwrap_err();
    assert!(matches!(e, GrantError::Unsupported { .. }), "{e:?}");
    assert_eq!(e.exit_code(), 3);
    assert!(e.to_string().contains("delegated-client-actors"), "{e}");
    assert!(h.to("POST", "/v1/tokens/grants").is_empty(), "no grant may be created on an unsupporting host");
}

#[tokio::test]
async fn a_failed_redeem_deletes_the_grant_it_just_made() {
    let h = grant_host(900).await;
    h.with(|s| s.redeem_status = 500);
    let e = bounded(create_and_redeem(&h.url(), USER_TOKEN, &opts(false, None), false)).await.unwrap_err();
    assert_eq!(e.exit_code(), 1, "{e}");
    let del = h.to("DELETE", &format!("/v1/tokens/grants/{GRANT_ID}"));
    assert_eq!(del.len(), 1, "the half-made grant must be revoked");
    assert_eq!(del[0].header("authorization"), Some(format!("Bearer {USER_TOKEN}").as_str()));
}

#[tokio::test]
async fn the_users_bearer_does_not_go_over_plain_http_to_another_host() {
    let e = bounded(create_and_redeem("http://grant-test.invalid:9", USER_TOKEN, &opts(false, None), false))
        .await
        .unwrap_err();
    assert!(matches!(e, GrantError::Plaintext(_)), "{e:?}");
    assert!(!e.to_string().contains(USER_TOKEN));
}

// ---- revoke and remove ------------------------------------------------------------------------------------------------

#[tokio::test]
async fn revoke_maps_204_to_deleted_and_404_to_already_gone() {
    let h = grant_host(900).await;
    assert_eq!(bounded(revoke(&h.url(), USER_TOKEN, GRANT_ID, false)).await.unwrap(), Revoked::Deleted);
    h.with(|s| s.delete_status = 404);
    assert_eq!(bounded(revoke(&h.url(), USER_TOKEN, GRANT_ID, false)).await.unwrap(), Revoked::AlreadyGone);
    h.with(|s| s.delete_status = 403);
    assert_eq!(bounded(revoke(&h.url(), USER_TOKEN, GRANT_ID, false)).await.unwrap_err().exit_code(), 4);
}

#[tokio::test]
async fn remove_drops_local_state_only_after_the_host_confirmed_or_said_gone() {
    for (status, ok) in [(204u16, true), (404, true), (500, false), (403, false)] {
        let h = grant_host(900).await;
        h.with(|s| s.delete_status = status);
        let d = Dir::new("rm");
        let store = FileStore::new(&d.config());
        store.save("agent", &rec(&h.url())).unwrap();
        let r = bounded(remove(&store, "agent", USER_TOKEN, false)).await;
        assert_eq!(r.is_ok(), ok, "{status}: {r:?}");
        assert_eq!(store.load("agent").unwrap().is_some(), !ok, "{status}: local state");
        assert_eq!(h.to("DELETE", &format!("/v1/tokens/grants/{GRANT_ID}")).len(), 1, "{status}");
    }
}
