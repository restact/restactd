//! The Keychain-backed grant store, driven through an in-memory vault: the secret stays out of the
//! TOML file, rotation saves it before the token is used, removal and a failed create clean up
//! both halves, and every vault failure is exit 2 naming the Keychain.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::grant_support::*;
use restact::grant::{
    keychain_error, remove, secret_location_warning, FileStore, GrantRecord, GrantSession, GrantStore, KeychainStore,
    MemoryVault, Secret, SecretStore, StoreKind,
};
use restact::testing::bounded;
use std::time::Duration;

const CTX: &str = "agent";

fn rec(url: &str, secret: Option<&str>) -> GrantRecord {
    let mut r = GrantRecord::parse(&record_toml(url, "x")).unwrap();
    r.store = StoreKind::Keychain;
    r.secret = secret.map(Secret::new);
    r
}

fn store(d: &Dir, v: &MemoryVault) -> KeychainStore<MemoryVault> {
    KeychainStore::new(&d.config(), v.clone())
}
fn file_text(d: &Dir) -> String {
    std::fs::read_to_string(d.grant_file(CTX)).unwrap()
}
fn session(d: &Dir, v: &MemoryVault, url: &str) -> GrantSession<KeychainStore<MemoryVault>> {
    let s = store(d, v);
    s.save(CTX, &rec(url, Some(SECRET0))).unwrap();
    GrantSession::new(s, CTX, url, false)
}

#[test]
fn keychain_save_load_lock_and_reached_tracking() {
    // Save keeps secret in vault & out of TOML; File store kind forced to Keychain; load joins both.
    let d = Dir::new("kc-save");
    let v = MemoryVault::new();
    let s = store(&d, &v);
    s.save(CTX, &rec("http://127.0.0.1:1", Some(SECRET0))).unwrap();
    assert_eq!(v.peek(GRANT_ID).as_deref(), Some(SECRET0));
    let t = file_text(&d);
    assert!(
        !t.contains(SECRET0)
            && !t.contains("secret")
            && t.contains("store = \"keychain\"")
            && t.contains(GRANT_ID)
            && t.contains(ACTOR),
        "{t}"
    );
    let loaded = s.load(CTX).unwrap().unwrap();
    assert_eq!(
        (loaded.secret.as_ref().map(Secret::expose), loaded.store, s.load("other").unwrap()),
        (Some(SECRET0), StoreKind::Keychain, None)
    );

    let d2 = Dir::new("kc-force");
    let v2 = MemoryVault::new();
    let mut r = rec("http://127.0.0.1:1", Some(SECRET0));
    r.store = StoreKind::File;
    store(&d2, &v2).save(CTX, &r).unwrap();
    assert!(!file_text(&d2).contains(SECRET0) && v2.peek(GRANT_ID).as_deref() == Some(SECRET0));

    // Vault failure on save / load -> exit 2 naming Keychain, no secret, no half-saved file.
    let d3 = Dir::new("kc-saveerr");
    let v3 = MemoryVault::new();
    v3.fail_set(true);
    let mut reached = false;
    let e = store(&d3, &v3).save_noting(CTX, &rec("http://127.0.0.1:1", Some(SECRET0)), &mut reached).unwrap_err();
    assert!(
        e.exit_code() == 2
            && e.to_string().contains("Keychain")
            && !e.to_string().contains(SECRET0)
            && !d3.grant_file(CTX).exists()
            && !reached
    );

    v.fail_get(true);
    let e = s.load(CTX).unwrap_err();
    assert!(e.exit_code() == 2 && e.to_string().contains("Keychain"));
    v.fail_get(false);

    // Per-context file lock.
    let _held = s.lock(CTX, Duration::ZERO).unwrap();
    assert_eq!(s.lock(CTX, Duration::from_millis(100)).err().expect("lock fails").exit_code(), 2);
    assert!(d.grants().join("agent.lock").exists());

    // save_noting reached=true on success and when file write fails after vault write.
    let d4 = Dir::new("kc-reach-done");
    let v4 = MemoryVault::new();
    let mut reached = false;
    store(&d4, &v4).save_noting(CTX, &rec("http://127.0.0.1:1", Some(SECRET0)), &mut reached).unwrap();
    assert!(reached);

    use std::os::unix::fs::PermissionsExt;
    let d5 = Dir::new("kc-reach-ok");
    let v5 = MemoryVault::new();
    std::fs::create_dir(d5.grants()).unwrap();
    std::fs::set_permissions(d5.grants(), std::fs::Permissions::from_mode(0o500)).unwrap();
    let mut reached = false;
    let res = store(&d5, &v5).save_noting(CTX, &rec("http://127.0.0.1:1", Some(SECRET0)), &mut reached);
    std::fs::set_permissions(d5.grants(), std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(res.is_err() && reached && v5.peek(GRANT_ID).as_deref() == Some(SECRET0));
}

#[tokio::test]
async fn keychain_exchange_rotation_and_vault_failures() {
    // Exchange presents vault secret & stores rotated one in vault, never file.
    let h = grant_host(900).await;
    let d = Dir::new("kc-rotate");
    let v = MemoryVault::new();
    let s = session(&d, &v, &h.url());
    bounded(s.token()).await.unwrap();
    assert_eq!(
        form(&h.exchange_requests()[0].body).iter().find(|(k, _)| k == "actor_token").map(|(_, v)| v.as_str()),
        Some(SECRET0)
    );
    assert_eq!(v.peek(GRANT_ID).as_deref(), Some("grant-secret-1-do-not-leak"));
    bounded(s.refresh()).await.unwrap();
    assert_eq!(
        form(&h.exchange_requests()[1].body).iter().find(|(k, _)| k == "actor_token").map(|(_, v)| v.as_str()),
        Some("grant-secret-1-do-not-leak")
    );
    for sec in [SECRET0, "grant-secret-1-do-not-leak", "grant-secret-2-do-not-leak"] {
        assert!(!file_text(&d).contains(sec));
    }
    assert_eq!(h.errors(), Vec::<String>::new());

    // Vault set failure on rotation -> exit 2 naming Keychain, no secret leaked, old secret stays.
    let h = grant_host(900).await;
    let d = Dir::new("kc-rotate-fail");
    let v = MemoryVault::new();
    let s = session(&d, &v, &h.url());
    v.fail_set(true);
    let e = bounded(s.token()).await.unwrap_err();
    assert!(
        e.exit_code() == 2
            && e.to_string().contains("Keychain")
            && !e.to_string().contains("access-token")
            && !e.to_string().contains("grant-secret-1")
    );
    assert_eq!(v.peek(GRANT_ID).as_deref(), Some(SECRET0));

    // Locked keychain on token() -> exit 2 before any request.
    let h = grant_host(900).await;
    let d = Dir::new("kc-locked");
    let v = MemoryVault::new();
    let s = session(&d, &v, &h.url());
    v.fail_get(true);
    let e = bounded(s.token()).await.unwrap_err();
    assert!(e.exit_code() == 2 && e.to_string().contains("Keychain") && h.requests().is_empty());
}

#[tokio::test]
async fn keychain_missing_secret_and_ended_records() {
    let h = grant_host(900).await;
    let d = Dir::new("kc-missing");
    let v = MemoryVault::new();
    FileStore::new(&d.config()).save(CTX, &rec(&h.url(), None)).unwrap();
    let e = bounded(GrantSession::new(store(&d, &v), CTX, &h.url(), false).token()).await.unwrap_err();
    let m = e.to_string();
    assert!(
        e.exit_code() == 2
            && m.contains("Keychain")
            && m.contains("grant create agent")
            && !m.contains("grant file")
            && h.requests().is_empty(),
        "{m}"
    );

    let d2 = Dir::new("kc-ended");
    let mut r = rec(&h.url(), None);
    r.ended = true;
    FileStore::new(&d2.config()).save(CTX, &r).unwrap();
    let e = bounded(GrantSession::new(store(&d2, &v), CTX, &h.url(), false).token()).await.unwrap_err();
    assert!(e.exit_code() == 4 && h.requests().is_empty());
}

#[tokio::test]
async fn keychain_remove_revoke_and_delete_errors() {
    // Happy path: revokes, deletes vault & file, never reads secret from vault.
    let h = grant_host(900).await;
    let d = Dir::new("kc-rm");
    let v = MemoryVault::new();
    let s = store(&d, &v);
    s.save(CTX, &rec(&h.url(), Some(SECRET0))).unwrap();
    bounded(remove(&s, CTX, USER_TOKEN, false)).await.unwrap();
    assert_eq!(h.to("DELETE", &format!("/act/tokens/grants/{GRANT_ID}")).len(), 1);
    assert!(v.peek(GRANT_ID).is_none() && !d.grant_file(CTX).exists());
    assert!(v.ops().into_iter().all(|o| !o.starts_with("get ")), "remove never reads secret");

    // Host refuses revoke (500) -> keeps vault secret and file.
    let h = grant_host(900).await;
    h.with(|st| st.delete_status = 500);
    let d = Dir::new("kc-rm-keep");
    let v = MemoryVault::new();
    let s = store(&d, &v);
    s.save(CTX, &rec(&h.url(), Some(SECRET0))).unwrap();
    bounded(remove(&s, CTX, USER_TOKEN, false)).await.unwrap_err();
    assert!(v.peek(GRANT_ID).as_deref() == Some(SECRET0) && d.grant_file(CTX).exists());

    // Missing keychain item still allows remove.
    let h = grant_host(900).await;
    let d = Dir::new("kc-rm-damaged");
    let v = MemoryVault::new();
    FileStore::new(&d.config()).save(CTX, &rec(&h.url(), None)).unwrap();
    bounded(remove(&store(&d, &v), CTX, USER_TOKEN, false)).await.unwrap();
    assert!(!d.grant_file(CTX).exists());

    // Direct delete vault failure -> exit 2 naming Keychain, keeps file.
    let d = Dir::new("kc-rm-err");
    let v = MemoryVault::new();
    let s = store(&d, &v);
    s.save(CTX, &rec("http://127.0.0.1:1", Some(SECRET0))).unwrap();
    v.fail_delete(true);
    let e = s.delete(CTX).unwrap_err();
    assert!(e.exit_code() == 2 && e.to_string().contains("Keychain") && d.grant_file(CTX).exists());

    // Vault delete fails after revoke -> says revoked & names security delete-generic-password command.
    let h = grant_host(900).await;
    let d = Dir::new("kc-rm-revoked");
    let v = MemoryVault::new();
    let s = store(&d, &v);
    s.save(CTX, &rec(&h.url(), Some(SECRET0))).unwrap();
    v.fail_delete(true);
    let e = bounded(remove(&s, CTX, USER_TOKEN, false)).await.unwrap_err();
    let t = e.to_string();
    assert!(
        e.exit_code() == 2
            && t.contains("was revoked")
            && t.contains(&format!("security delete-generic-password -s restact -a {GRANT_ID}"))
            && !t.contains(SECRET0),
        "{t}"
    );
    assert_eq!(h.to("DELETE", &format!("/act/tokens/grants/{GRANT_ID}")).len(), 1);
}

#[test]
fn keychain_os_error_mapping_and_secret_location_warning() {
    for code in [-25308, -25315, -25307, -25291] {
        let e = keychain_error(code, "User interaction is not allowed.");
        let t = e.to_string();
        assert!(
            e.exit_code() == 2
                && t.contains("locked or unavailable")
                && t.contains("security unlock-keychain")
                && t.contains("User interaction is not allowed."),
            "{code}: {t}"
        );
    }
    for code in [-128, -25293] {
        let e = keychain_error(code, "The user name or passphrase you entered is not correct.");
        let t = e.to_string();
        assert!(
            e.exit_code() == 2
                && t.contains("refused access")
                && t.contains("denied or cancelled")
                && !t.contains("locked")
                && !t.contains("unlock-keychain")
                && t.contains("The user name or passphrase you entered is not correct."),
            "{code}: {t}"
        );
    }
    let e = keychain_error(-50, "One or more parameters passed to a function were not valid.");
    let t = e.to_string();
    assert!(
        e.exit_code() == 2 && t.starts_with("the login Keychain refused: ") && !t.contains("unlock-keychain"),
        "{t}"
    );

    let w = secret_location_warning(StoreKind::File, "/home/u/.config/restact/grants/agent.toml").unwrap();
    assert!(w.contains("may be able to read") && w.contains("/home/u/.config/restact/grants/agent.toml"), "{w}");
    assert_eq!(secret_location_warning(StoreKind::Keychain, "/home/u/.config/restact/grants"), None);
}
