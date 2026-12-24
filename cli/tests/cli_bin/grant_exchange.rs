//! Grant exchange: encoding, replies, subject check, the 900 s cap, save-before-use, the single
//! retry, the lock across two refreshers, the plaintext rule, create/redeem and remove.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::grant_support::*;
use restact::grant::{
    create_and_redeem, refuse_env_token, remove, revoke, CreateOpts, FileStore, GrantError, GrantRecord, GrantSession,
    Lock, Pending, Revoked, Secret, SecretStore, StoreKind, TOKEN_CAP_SECS,
};
use restact::testing::bounded;
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn rec(url: &str) -> GrantRecord {
    GrantRecord::parse(&record_toml(url, SECRET0)).unwrap()
}

fn session(d: &Dir, url: &str) -> GrantSession<FileStore> {
    let s = FileStore::new(&d.config());
    s.save("agent", &rec(url)).unwrap();
    GrantSession::new(s, "agent", url, false)
}

fn on_disk(d: &Dir) -> GrantRecord {
    FileStore::new(&d.config()).load("agent").unwrap().unwrap()
}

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

/// Records whether the context's lock is free while a save's syncs run, and can fail them.
struct ProbeSync {
    inner: FileStore,
    lock_free: Arc<Mutex<Option<bool>>>,
    fail: bool,
}
impl SecretStore for ProbeSync {
    fn load(&self, c: &str) -> Result<Option<GrantRecord>, GrantError> {
        self.inner.load(c)
    }
    fn save(&self, c: &str, r: &GrantRecord) -> Result<(), GrantError> {
        self.inner.save(c, r)
    }
    fn save_visible(&self, c: &str, r: &GrantRecord) -> Result<Pending, GrantError> {
        let pending = self.inner.save_visible(c, r)?;
        let (probe, ctx, lock_free, fail) = (self.inner.clone(), c.to_string(), self.lock_free.clone(), self.fail);
        Ok(Pending::new(move || {
            *lock_free.lock().unwrap() = Some(probe.lock(&ctx, Duration::ZERO).is_ok());
            if fail {
                return Err(GrantError::Store("fsync: input/output error".into()));
            }
            pending.finish()
        }))
    }
    fn delete(&self, c: &str) -> Result<(), GrantError> {
        self.inner.delete(c)
    }
    fn lock(&self, c: &str, w: Duration) -> Result<Lock, GrantError> {
        self.inner.lock(c, w)
    }
}

fn probe_session(d: &Dir, url: &str, fail: bool) -> (GrantSession<ProbeSync>, Arc<Mutex<Option<bool>>>) {
    let inner = FileStore::new(&d.config());
    inner.save("agent", &rec(url)).unwrap();
    let lock_free = Arc::new(Mutex::new(None));
    (GrantSession::new(ProbeSync { inner, lock_free: lock_free.clone(), fail }, "agent", url, false), lock_free)
}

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

#[tokio::test]
async fn the_syncs_of_a_rotated_secret_run_after_the_lock_is_released() {
    // A sync can take seconds on a busy disk; under the lock it would queue every parallel command behind it.
    let h = grant_host(900).await;
    let d = Dir::new("syncfree");
    let (s, lock_free) = probe_session(&d, &h.url(), false);
    let t = bounded(s.token()).await.unwrap();
    assert_eq!(t.value.expose(), "access-token-1-do-not-leak");
    assert_eq!(*lock_free.lock().unwrap(), Some(true), "the syncs ran while the lock was held");
    assert_eq!(on_disk(&d).secret.unwrap().expose(), "grant-secret-1-do-not-leak");
}

#[tokio::test]
async fn a_failed_sync_drops_the_token_and_keeps_the_saved_secret() {
    let h = grant_host(900).await;
    let d = Dir::new("syncfail");
    let (s, _) = probe_session(&d, &h.url(), true);
    let e = bounded(s.token()).await.unwrap_err();
    let m = e.to_string();
    assert!(m.contains("input/output error") && m.contains("saved but not synced"), "{m}");
    assert!(!m.contains("do-not-leak"), "{m}");
    // The rotated secret is the one on disk, so the next command uses it rather than the retired one.
    assert_eq!(on_disk(&d).secret.unwrap().expose(), "grant-secret-1-do-not-leak");
    assert_eq!(h.exchange_requests().len(), 1);
}

#[tokio::test]
async fn exchange_form_encoding_rotation_reuse_refresh_and_cap() {
    // Form POST encoding, no Authorization header, rotated secret on disk (0600), cached reuse, forced refresh.
    let h = grant_host(900).await;
    let d = Dir::new("enc");
    let s = session(&d, &h.url());
    let t1 = bounded(s.token()).await.unwrap();
    assert_eq!(t1.value.expose(), "access-token-1-do-not-leak");
    assert_eq!(on_disk(&d).secret.unwrap().expose(), "grant-secret-1-do-not-leak");
    let fm = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(d.grant_file("agent")).unwrap().permissions());
    assert_eq!(fm & 0o777, 0o600);

    let ex = h.exchange_requests();
    assert_eq!((ex.len(), ex[0].header("authorization")), (1, None));
    let f = form(&ex[0].body);
    let get = |k: &str| f.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    assert_eq!(get("grant_type"), Some("urn:ietf:params:oauth:grant-type:token-exchange"));
    assert_eq!(get("subject_token"), Some(GRANT_ID));
    assert_eq!(get("subject_token_type"), Some("urn:restact:params:oauth:token-type:grant"));
    assert_eq!(get("actor_token"), Some(SECRET0));
    assert_eq!(get("actor_token_type"), Some("urn:restact:params:oauth:token-type:grant-secret"));

    // Cached reuse vs forced refresh.
    assert_eq!(bounded(s.token()).await.unwrap().value, t1.value);
    assert_eq!(h.exchange_requests().len(), 1);
    let t2 = bounded(s.refresh()).await.unwrap();
    assert_ne!(t1.value, t2.value);
    assert_eq!(h.exchange_requests().len(), 2);
    assert_eq!(h.errors(), Vec::<String>::new());

    // Short TTL (< 60s) re-exchanges; huge TTL capped at TOKEN_CAP_SECS (900s).
    let h_short = grant_host(2).await;
    let d_short = Dir::new("short");
    let s_short = session(&d_short, &h_short.url());
    assert_ne!(bounded(s_short.token()).await.unwrap().value, bounded(s_short.token()).await.unwrap().value);
    assert_eq!((h_short.exchange_requests().len(), h_short.errors()), (2, Vec::<String>::new()));

    let h_cap = grant_host(86_400).await;
    let d_cap = Dir::new("cap");
    let capped = bounded(session(&d_cap, &h_cap.url()).token()).await.unwrap();
    assert!(capped.expires_in <= TOKEN_CAP_SECS && capped.expires_in > 800, "{}", capped.expires_in);

    // Concurrent refresh_after on same failed token makes one exchange & shares result.
    let h_conc = grant_host(900).await;
    let d_conc = Dir::new("after401");
    let sc = Arc::new(session(&d_conc, &h_conc.url()));
    let failed = bounded(sc.token()).await.unwrap().value.expose().to_string();
    let mut tasks = Vec::new();
    for _ in 0..4 {
        let (sc, failed) = (sc.clone(), failed.clone());
        tasks.push(tokio::spawn(async move { sc.refresh_after(&failed).await.unwrap().value.expose().to_string() }));
    }
    let mut got = Vec::new();
    for t in tasks {
        got.push(bounded(t).await.unwrap());
    }
    assert!(got.iter().all(|t| *t != failed && *t == got[0]) && h_conc.exchange_requests().len() == 2);
}

#[tokio::test]
async fn exchange_replies_ended_errors_subject_mismatch_and_save_before_check() {
    // Revoked grant ends on disk; later calls (same & fresh process) fail without hitting host.
    let h = grant_host(900).await;
    h.with(|s| s.revoked = true);
    let d = Dir::new("ended");
    let s = session(&d, &h.url());
    let e = bounded(s.token()).await.unwrap_err();
    assert!(matches!(e, GrantError::Ended { .. }) && e.exit_code() == 4 && on_disk(&d).ended);
    let before = h.requests().len();
    assert_eq!(
        bounded(s.token()).await.unwrap_err().to_string(),
        "the grant for context agent has ended; run `restact grant create agent` again"
    );
    let s2 = GrantSession::new(FileStore::new(&d.config()), "agent", &h.url(), false);
    assert!(bounded(s2.token()).await.unwrap_err().to_string().contains("has ended"));
    assert_eq!(h.requests().len(), before);

    // 429/500/503 do not end grant, do not retry, keep secret unchanged.
    for code in [429u16, 500, 503] {
        let h = grant_host(900).await;
        h.with(|s| s.script.push_back(Script::Reply(code, json!({"status": code}))));
        let d = Dir::new(&format!("status-{code}"));
        let e = bounded(session(&d, &h.url()).token()).await.unwrap_err();
        let r = on_disk(&d);
        assert!(
            e.exit_code() == 1
                && !matches!(e, GrantError::Ended { .. })
                && h.exchange_requests().len() == 1
                && !r.ended
                && r.secret.unwrap().expose() == SECRET0,
            "{code}"
        );
    }

    // Subject mismatch ends grant, drops secret, never leaks access token, blocks further requests.
    let h = grant_host(900).await;
    h.with(|s| s.reply_subject = "mallory".into());
    let d = Dir::new("subject");
    let s = session(&d, &h.url());
    let e = bounded(s.token()).await.unwrap_err();
    let r = on_disk(&d);
    assert!(
        matches!(e, GrantError::SubjectMismatch)
            && !e.to_string().contains("access-token")
            && r.ended
            && r.secret.is_none()
    );
    let before = h.requests().len();
    assert_eq!((bounded(s.token()).await.unwrap_err().exit_code(), h.requests().len()), (4, before));

    // Rotated secret saved even if access_token missing; wrong subject still ends & clears secret.
    let h1 = grant_host(900).await;
    h1.with(|s| {
        s.script.push_back(Script::Reply(200, json!({"subject": SUBJECT, "grant_secret": "rotated-secret-xyz"})))
    });
    let d1 = Dir::new("rotated-no-token");
    assert!(!matches!(bounded(session(&d1, &h1.url()).token()).await.unwrap_err(), GrantError::SubjectMismatch));
    assert_eq!(on_disk(&d1).secret.unwrap().expose(), "rotated-secret-xyz");

    let h2 = grant_host(900).await;
    h2.with(|s| {
        s.script.push_back(Script::Reply(
            200,
            json!({"subject": "mallory", "access_token": "t", "grant_secret": "rotated-secret-abc"}),
        ))
    });
    let d2 = Dir::new("rotated-mismatch");
    assert!(matches!(bounded(session(&d2, &h2.url()).token()).await.unwrap_err(), GrantError::SubjectMismatch));
    let r2 = on_disk(&d2);
    assert!(r2.ended && r2.secret.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn exchange_save_failure_and_delete_during_refresh_race() {
    // FailingSave never returns token or leaks secret, keeps old secret on disk.
    let h = grant_host(900).await;
    let d = Dir::new("savefail");
    let inner = FileStore::new(&d.config());
    inner.save("agent", &rec(&h.url())).unwrap();
    let s = GrantSession::new(FailingSave { inner, armed: Arc::new(AtomicBool::new(true)) }, "agent", &h.url(), false);
    let e = bounded(s.token()).await.unwrap_err();
    assert!(
        matches!(e, GrantError::Store(_))
            && e.exit_code() == 2
            && !e.to_string().contains("access-token")
            && !e.to_string().contains("grant-secret-1")
    );
    assert_eq!(on_disk(&d).secret.unwrap().expose(), SECRET0);

    // Delete during slow refresh leaves no record behind.
    let h2 = grant_host(900).await;
    let d2 = Dir::new("delrace");
    let inner2 = FileStore::new(&d2.config());
    inner2.save("agent", &rec(&h2.url())).unwrap();
    let s2 = GrantSession::new(SlowSave { inner: inner2.clone() }, "agent", &h2.url(), false);
    let refresh = tokio::spawn(async move { s2.token().await.map(|_| ()) });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let del = tokio::task::spawn_blocking(move || inner2.delete("agent"));
    assert!(refresh.await.unwrap().is_ok());
    del.await.unwrap().unwrap();
    assert!(!d2.grant_file("agent").exists());
    assert!(bounded(GrantSession::new(FileStore::new(&d2.config()), "agent", &h2.url(), false).token()).await.is_err());
    assert!(!d2.grant_file("agent").exists());
}

#[tokio::test]
async fn exchange_transport_retry_once_and_final_failure() {
    let h1 = grant_host(900).await;
    h1.with(|s| s.script.push_back(Script::Drop));
    let d1 = Dir::new("retry1");
    let t = bounded(session(&d1, &h1.url()).token()).await.unwrap();
    assert_eq!(t.value.expose(), "access-token-1-do-not-leak");
    let ex = h1.exchange_requests();
    let secret =
        |r: &restact::testing::CapturedRequest| form(&r.body).into_iter().find(|(k, _)| k == "actor_token").unwrap().1;
    assert_eq!((ex.len(), secret(&ex[0])), (2, secret(&ex[1])));

    let h2 = grant_host(900).await;
    h2.with(|s| {
        s.script.push_back(Script::Drop);
        s.script.push_back(Script::Drop);
    });
    let d2 = Dir::new("retry2");
    let e = bounded(session(&d2, &h2.url()).token()).await.unwrap_err();
    assert!(
        matches!(e, GrantError::Transport(_))
            && e.exit_code() == 5
            && h2.exchange_requests().len() == 2
            && !on_disk(&d2).ended
    );
}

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
    assert!(!h.with(|s| s.revoked) && h.errors().is_empty() && h.exchange_requests().len() == 12);
    assert_eq!(on_disk(&d).secret.unwrap().expose(), h.with(|s| s.secret.clone()));
}

#[tokio::test]
async fn exchange_plaintext_redaction_and_env_token_refusal() {
    // Plaintext refusal lifted by allow-plaintext.
    let d = Dir::new("plain");
    let url = "http://grant-test.invalid:9";
    FileStore::new(&d.config()).save("agent", &rec(url)).unwrap();
    let e = bounded(GrantSession::new(FileStore::new(&d.config()), "agent", url, false).token()).await.unwrap_err();
    assert!(
        matches!(e, GrantError::Plaintext(_))
            && e.exit_code() == 2
            && e.to_string().contains("plain http")
            && !e.to_string().contains(SECRET0)
    );
    assert!(matches!(
        bounded(GrantSession::new(FileStore::new(&d.config()), "agent", url, true).token()).await.unwrap_err(),
        GrantError::Transport(_)
    ));

    // Debug & error redaction.
    let h = grant_host(900).await;
    let d2 = Dir::new("noleak");
    let s = session(&d2, &h.url());
    let t = bounded(s.token()).await.unwrap();
    let shown = format!("{s:?} {t:?}");
    for leak in ["access-token-1", SECRET0, "grant-secret-1"] {
        assert!(!shown.contains(leak), "{leak}: {shown}");
    }
    for script in [Script::Reply(400, json!({"detail": SECRET0})), Script::Reply(500, json!({}))] {
        h.with(|st| st.script.push_back(script));
        let e = bounded(s.refresh()).await.unwrap_err().to_string();
        assert!(!e.contains(SECRET0) && !e.contains("grant-secret-1"), "{e}");
    }

    // RESTACT_TOKEN refused on grant context.
    let e = refuse_env_token("agent", Some("full-authority-token")).unwrap_err();
    let m = e.to_string();
    assert!(
        e.exit_code() == 2
            && m.contains("RESTACT_TOKEN")
            && m.contains("grant context")
            && m.contains("agent")
            && !m.contains("full-authority-token")
    );
    refuse_env_token("agent", None).unwrap();
    refuse_env_token("agent", Some("")).unwrap();
}

#[tokio::test]
async fn create_and_redeem_pkce_options_unsupported_rollback_and_plaintext() {
    let opts = |write, ttl| CreateOpts { label: "my agent".into(), write, ttl_secs: ttl };

    // Read-only default PKCE flow.
    let h = grant_host(900).await;
    let r = bounded(create_and_redeem(&h.url(), USER_TOKEN, &opts(false, None), false)).await.unwrap();
    let reqs = h.requests();
    let paths: Vec<_> = reqs.iter().map(|r| format!("{} {}", r.method, r.path)).collect();
    assert_eq!(paths, ["GET /.well-known/restact", "POST /act/tokens/grants", "POST /act/tokens/grants/redeem"]);
    let create: serde_json::Value = serde_json::from_slice(&reqs[1].body).unwrap();
    assert_eq!(reqs[1].header("authorization"), Some(format!("Bearer {USER_TOKEN}").as_str()));
    assert_eq!(
        (
            &create["client"]["label"],
            &create["client"]["code_challenge_method"],
            &create["read_only"],
            create.get("ttl_seconds")
        ),
        (&json!("my agent"), &json!("S256"), &json!(true), None)
    );
    assert_eq!((reqs[2].header("authorization"), h.errors()), (None, Vec::<String>::new()));
    assert_eq!(
        (
            r.grant_id.as_str(),
            r.actor.as_str(),
            r.subject.as_str(),
            r.read_only,
            r.store,
            r.secret.as_ref().map(Secret::expose),
            r.url.as_str()
        ),
        (GRANT_ID, ACTOR, SUBJECT, true, StoreKind::File, Some(SECRET0), h.url().as_str())
    );
    assert!(r.expires_at > now() + 3000);

    // Write + TTL.
    let h2 = grant_host(900).await;
    let r2 = bounded(create_and_redeem(&h2.url(), USER_TOKEN, &opts(true, Some(7200)), false)).await.unwrap();
    let c2: serde_json::Value = serde_json::from_slice(&h2.to("POST", "/act/tokens/grants")[0].body).unwrap();
    assert!(
        (&c2["read_only"], &c2["ttl_seconds"]) == (&json!(false), &json!(7200))
            && !r2.read_only
            && r2.expires_at > now() + 7000
    );

    // Unsupported host (missing delegated-client-actors).
    let h3 = grant_host(900).await;
    h3.with(|s| s.features = vec!["delegated-tokens".into()]);
    let e = bounded(create_and_redeem(&h3.url(), USER_TOKEN, &opts(false, None), false)).await.unwrap_err();
    assert!(
        matches!(e, GrantError::Unsupported { .. })
            && e.exit_code() == 3
            && e.to_string().contains("delegated-client-actors")
            && h3.to("POST", "/act/tokens/grants").is_empty()
    );

    // Failed redeem revokes half-made grant.
    let h4 = grant_host(900).await;
    h4.with(|s| s.redeem_status = 500);
    assert_eq!(
        bounded(create_and_redeem(&h4.url(), USER_TOKEN, &opts(false, None), false)).await.unwrap_err().exit_code(),
        1
    );
    let del = h4.to("DELETE", &format!("/act/tokens/grants/{GRANT_ID}"));
    assert_eq!((del.len(), del[0].header("authorization")), (1, Some(format!("Bearer {USER_TOKEN}").as_str())));

    // Plaintext refusal redacts user token.
    let e = bounded(create_and_redeem("http://grant-test.invalid:9", USER_TOKEN, &opts(false, None), false))
        .await
        .unwrap_err();
    assert!(matches!(e, GrantError::Plaintext(_)) && !e.to_string().contains(USER_TOKEN));
}

#[tokio::test]
async fn revoke_and_remove_status_mapping() {
    let h = grant_host(900).await;
    assert_eq!(bounded(revoke(&h.url(), USER_TOKEN, GRANT_ID, false)).await.unwrap(), Revoked::Deleted);
    h.with(|s| s.delete_status = 404);
    assert_eq!(bounded(revoke(&h.url(), USER_TOKEN, GRANT_ID, false)).await.unwrap(), Revoked::AlreadyGone);
    h.with(|s| s.delete_status = 403);
    assert_eq!(bounded(revoke(&h.url(), USER_TOKEN, GRANT_ID, false)).await.unwrap_err().exit_code(), 4);

    for (status, ok) in [(204u16, true), (404, true), (500, false), (403, false)] {
        let h = grant_host(900).await;
        h.with(|s| s.delete_status = status);
        let d = Dir::new(&format!("rm-{status}"));
        let store = FileStore::new(&d.config());
        store.save("agent", &rec(&h.url())).unwrap();
        let r = bounded(remove(&store, "agent", USER_TOKEN, false)).await;
        assert_eq!(
            (
                r.is_ok(),
                store.load("agent").unwrap().is_some(),
                h.to("DELETE", &format!("/act/tokens/grants/{GRANT_ID}")).len()
            ),
            (ok, !ok, 1),
            "{status}"
        );
    }
}
