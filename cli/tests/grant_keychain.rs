//! The Keychain-backed grant store, driven through an in-memory vault: the secret stays out of the
//! TOML file, rotation saves it before the token is used, removal and a failed create clean up
//! both halves, and every vault failure is exit 2 naming the Keychain.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod grant_support;

use grant_support::*;
use restact::grant::{
    keychain_error, remove, secret_location_warning, FileStore, GrantRecord,
    GrantSession, GrantStore, KeychainStore, MemoryVault, Secret, SecretStore, StoreKind,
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

/// A session on a Keychain grant: metadata in the file, the secret only in the vault.
fn session(d: &Dir, v: &MemoryVault, url: &str) -> GrantSession<KeychainStore<MemoryVault>> {
    let s = store(d, v);
    s.save(CTX, &rec(url, Some(SECRET0))).unwrap();
    GrantSession::new(s, CTX, url, false)
}

// ---- the secret stays out of the file --------------------------------------------------------------

#[test]
fn save_keeps_the_secret_in_the_vault_and_out_of_the_toml_file() {
    let d = Dir::new("kc-save");
    let v = MemoryVault::new();
    store(&d, &v).save(CTX, &rec("http://127.0.0.1:1", Some(SECRET0))).unwrap();
    assert_eq!(v.peek(GRANT_ID).as_deref(), Some(SECRET0));
    let t = file_text(&d);
    assert!(!t.contains(SECRET0), "{t}");
    assert!(!t.contains("secret"), "no secret key at all: {t}");
    assert!(t.contains("store = \"keychain\""), "{t}");
    assert!(t.contains(GRANT_ID) && t.contains(ACTOR), "the metadata stays in the file: {t}");
}

#[test]
fn a_record_saved_as_a_file_grant_is_written_as_keychain_with_no_secret() {
    let d = Dir::new("kc-force");
    let v = MemoryVault::new();
    let mut r = rec("http://127.0.0.1:1", Some(SECRET0));
    r.store = StoreKind::File;
    store(&d, &v).save(CTX, &r).unwrap();
    assert!(!file_text(&d).contains(SECRET0));
    assert_eq!(v.peek(GRANT_ID).as_deref(), Some(SECRET0));
}

#[test]
fn load_joins_the_file_and_the_vault() {
    let d = Dir::new("kc-load");
    let v = MemoryVault::new();
    let s = store(&d, &v);
    s.save(CTX, &rec("http://127.0.0.1:1", Some(SECRET0))).unwrap();
    let r = s.load(CTX).unwrap().unwrap();
    assert_eq!(r.secret.as_ref().map(Secret::expose), Some(SECRET0));
    assert_eq!(r.store, StoreKind::Keychain);
    assert_eq!(s.load("other").unwrap(), None);
}

#[test]
fn a_vault_failure_on_save_is_exit_2_and_names_the_keychain_and_writes_no_file() {
    let d = Dir::new("kc-saveerr");
    let v = MemoryVault::new();
    v.fail_set(true);
    let e = store(&d, &v).save(CTX, &rec("http://127.0.0.1:1", Some(SECRET0))).unwrap_err();
    assert_eq!(e.exit_code(), 2, "{e}");
    assert!(e.to_string().contains("Keychain"), "{e}");
    assert!(!e.to_string().contains(SECRET0));
    assert!(!d.grant_file(CTX).exists(), "no half-saved record");
}

#[test]
fn a_vault_failure_on_load_is_exit_2_and_names_the_keychain() {
    let d = Dir::new("kc-loaderr");
    let v = MemoryVault::new();
    let s = store(&d, &v);
    s.save(CTX, &rec("http://127.0.0.1:1", Some(SECRET0))).unwrap();
    v.fail_get(true);
    let e = s.load(CTX).unwrap_err();
    assert_eq!(e.exit_code(), 2, "{e}");
    assert!(e.to_string().contains("Keychain"), "{e}");
}

#[test]
fn the_lock_is_still_the_per_context_file_lock() {
    let d = Dir::new("kc-lock");
    let v = MemoryVault::new();
    let s = store(&d, &v);
    let _held = s.lock(CTX, Duration::ZERO).unwrap();
    let e = s.lock(CTX, Duration::from_millis(100)).err().expect("second lock waits then fails");
    assert_eq!(e.exit_code(), 2);
    assert!(d.grants().join("agent.lock").exists());
}

// ---- whether a save reached the vault -------------------------------------------------------------------

#[test]
fn a_save_that_fails_in_the_vault_is_not_reported_as_having_reached_it() {
    let d = Dir::new("kc-reach-fail");
    let v = MemoryVault::new();
    v.fail_set(true);
    let mut reached = false;
    let e = store(&d, &v)
        .save_noting(CTX, &rec("http://127.0.0.1:1", Some(SECRET0)), &mut reached)
        .unwrap_err();
    assert_eq!(e.exit_code(), 2, "{e}");
    assert!(!reached, "no item was written, so none needs removing");
}

#[test]
fn a_save_that_fails_after_the_vault_write_is_reported_as_having_reached_it() {
    use std::os::unix::fs::PermissionsExt;
    let d = Dir::new("kc-reach-ok");
    let v = MemoryVault::new();
    std::fs::create_dir(d.grants()).unwrap();
    std::fs::set_permissions(d.grants(), std::fs::Permissions::from_mode(0o500)).unwrap();
    let mut reached = false;
    let r = store(&d, &v).save_noting(CTX, &rec("http://127.0.0.1:1", Some(SECRET0)), &mut reached);
    std::fs::set_permissions(d.grants(), std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(r.is_err());
    assert!(reached, "the item exists and the caller must remove it");
    assert_eq!(v.peek(GRANT_ID).as_deref(), Some(SECRET0));
}

#[test]
fn a_save_that_succeeds_is_reported_as_having_reached_the_vault() {
    let d = Dir::new("kc-reach-done");
    let v = MemoryVault::new();
    let mut reached = false;
    store(&d, &v).save_noting(CTX, &rec("http://127.0.0.1:1", Some(SECRET0)), &mut reached).unwrap();
    assert!(reached);
}

// ---- rotation --------------------------------------------------------------------------------------------

#[tokio::test]
async fn an_exchange_presents_the_vault_secret_and_stores_the_rotated_one_there() {
    let h = grant_host(900).await;
    let d = Dir::new("kc-rotate");
    let v = MemoryVault::new();
    let s = session(&d, &v, &h.url());
    bounded(s.token()).await.unwrap();
    let f = form(&h.exchange_requests()[0].body);
    let sent = f.iter().find(|(k, _)| k == "actor_token").map(|(_, v)| v.as_str());
    assert_eq!(sent, Some(SECRET0));
    assert_eq!(v.peek(GRANT_ID).as_deref(), Some("grant-secret-1-do-not-leak"));
    bounded(s.refresh()).await.unwrap();
    let f = form(&h.exchange_requests()[1].body);
    let sent = f.iter().find(|(k, _)| k == "actor_token").map(|(_, v)| v.as_str());
    assert_eq!(sent, Some("grant-secret-1-do-not-leak"), "the second exchange reads the rotated secret");
    for secret in [SECRET0, "grant-secret-1-do-not-leak", "grant-secret-2-do-not-leak"] {
        assert!(!file_text(&d).contains(secret), "no secret in the file");
    }
    assert_eq!(h.errors(), Vec::<String>::new());
}

#[tokio::test]
async fn a_rotated_secret_the_vault_cannot_save_means_no_token_and_exit_2_naming_the_keychain() {
    let h = grant_host(900).await;
    let d = Dir::new("kc-rotate-fail");
    let v = MemoryVault::new();
    let s = session(&d, &v, &h.url());
    v.fail_set(true);
    let e = bounded(s.token()).await.unwrap_err();
    assert_eq!(e.exit_code(), 2, "{e}");
    assert!(e.to_string().contains("Keychain"), "{e}");
    assert!(!e.to_string().contains("access-token") && !e.to_string().contains("grant-secret-1"), "{e}");
    // The exchange was spent; the vault still holds the old secret and the next call finds that out.
    assert_eq!(v.peek(GRANT_ID).as_deref(), Some(SECRET0));
}

#[tokio::test]
async fn a_locked_keychain_is_exit_2_naming_the_keychain_before_any_request() {
    let h = grant_host(900).await;
    let d = Dir::new("kc-locked");
    let v = MemoryVault::new();
    let s = session(&d, &v, &h.url());
    v.fail_get(true);
    let e = bounded(s.token()).await.unwrap_err();
    assert_eq!(e.exit_code(), 2, "{e}");
    assert!(e.to_string().contains("Keychain"), "{e}");
    assert!(h.requests().is_empty(), "{:?}", h.requests());
}

#[tokio::test]
async fn a_record_with_no_secret_in_the_keychain_is_exit_2_naming_it_and_sends_nothing() {
    let h = grant_host(900).await;
    let d = Dir::new("kc-missing");
    let v = MemoryVault::new();
    // Metadata present, the vault entry gone (deleted by hand, or a new login keychain).
    FileStore::new(&d.config()).save(CTX, &rec(&h.url(), None)).unwrap();
    let s = GrantSession::new(store(&d, &v), CTX, &h.url(), false);
    let e = bounded(s.token()).await.unwrap_err();
    assert_eq!(e.exit_code(), 2, "{e}");
    let m = e.to_string();
    assert!(m.contains("Keychain") && m.contains("grant create agent"), "{m}");
    assert!(!m.contains("grant file"), "must not blame a file the secret is not in: {m}");
    assert!(h.requests().is_empty(), "{:?}", h.requests());
}

#[tokio::test]
async fn an_ended_record_is_ended_even_with_no_secret_in_the_keychain() {
    let h = grant_host(900).await;
    let d = Dir::new("kc-ended");
    let v = MemoryVault::new();
    let mut r = rec(&h.url(), None);
    r.ended = true;
    FileStore::new(&d.config()).save(CTX, &r).unwrap();
    let s = GrantSession::new(store(&d, &v), CTX, &h.url(), false);
    let e = bounded(s.token()).await.unwrap_err();
    assert_eq!(e.exit_code(), 4, "{e}");
    assert!(h.requests().is_empty());
}

// ---- remove ----------------------------------------------------------------------------------------------

#[tokio::test]
async fn remove_revokes_then_deletes_the_vault_secret_and_the_file() {
    let h = grant_host(900).await;
    let d = Dir::new("kc-rm");
    let v = MemoryVault::new();
    let s = store(&d, &v);
    s.save(CTX, &rec(&h.url(), Some(SECRET0))).unwrap();
    bounded(remove(&s, CTX, USER_TOKEN, false)).await.unwrap();
    assert_eq!(h.to("DELETE", &format!("/v1/tokens/grants/{GRANT_ID}")).len(), 1);
    assert_eq!(v.peek(GRANT_ID), None, "the Keychain item is deleted");
    assert!(!d.grant_file(CTX).exists());
}

#[tokio::test]
async fn remove_keeps_the_secret_when_the_host_refuses_the_revoke() {
    let h = grant_host(900).await;
    h.with(|s| s.delete_status = 500);
    let d = Dir::new("kc-rm-keep");
    let v = MemoryVault::new();
    let s = store(&d, &v);
    s.save(CTX, &rec(&h.url(), Some(SECRET0))).unwrap();
    bounded(remove(&s, CTX, USER_TOKEN, false)).await.unwrap_err();
    assert_eq!(v.peek(GRANT_ID).as_deref(), Some(SECRET0), "the user can retry");
    assert!(d.grant_file(CTX).exists());
}

#[tokio::test]
async fn remove_works_on_a_grant_whose_keychain_item_is_gone() {
    let h = grant_host(900).await;
    let d = Dir::new("kc-rm-damaged");
    let v = MemoryVault::new();
    FileStore::new(&d.config()).save(CTX, &rec(&h.url(), None)).unwrap();
    bounded(remove(&store(&d, &v), CTX, USER_TOKEN, false)).await.unwrap();
    assert!(!d.grant_file(CTX).exists());
}

#[test]
fn a_vault_delete_failure_is_exit_2_naming_the_keychain_and_keeps_the_file() {
    let d = Dir::new("kc-rm-err");
    let v = MemoryVault::new();
    let s = store(&d, &v);
    s.save(CTX, &rec("http://127.0.0.1:1", Some(SECRET0))).unwrap();
    v.fail_delete(true);
    let e = s.delete(CTX).unwrap_err();
    assert_eq!(e.exit_code(), 2, "{e}");
    assert!(e.to_string().contains("Keychain"), "{e}");
    assert!(d.grant_file(CTX).exists(), "the record that names the Keychain item stays");
}

// ---- remove, the finer points ----------------------------------------------------------------------

#[tokio::test]
async fn remove_never_reads_the_secret_from_the_vault() {
    let h = grant_host(900).await;
    let d = Dir::new("kc-rm-noread");
    let v = MemoryVault::new();
    let s = store(&d, &v);
    s.save(CTX, &rec(&h.url(), Some(SECRET0))).unwrap();
    bounded(remove(&s, CTX, USER_TOKEN, false)).await.unwrap();
    let reads: Vec<_> = v.ops().into_iter().filter(|o| o.starts_with("get ")).collect();
    assert!(reads.is_empty(), "removal needs no secret: {reads:?}");
}

#[tokio::test]
async fn a_failed_item_delete_after_the_revoke_says_the_grant_is_revoked_and_names_the_command() {
    let h = grant_host(900).await;
    let d = Dir::new("kc-rm-revoked");
    let v = MemoryVault::new();
    let s = store(&d, &v);
    s.save(CTX, &rec(&h.url(), Some(SECRET0))).unwrap();
    v.fail_delete(true);
    let e = bounded(remove(&s, CTX, USER_TOKEN, false)).await.unwrap_err();
    let t = e.to_string();
    assert_eq!(e.exit_code(), 2, "{t}");
    assert!(t.contains("was revoked"), "{t}");
    assert!(t.contains(&format!("security delete-generic-password -s restact -a {GRANT_ID}")), "{t}");
    assert!(!t.contains(SECRET0));
    assert_eq!(h.to("DELETE", &format!("/v1/tokens/grants/{GRANT_ID}")).len(), 1);
}

// ---- the OS error text -----------------------------------------------------------------------------

#[test]
fn a_locked_or_unavailable_keychain_is_exit_2_with_the_unlock_command() {
    // errSecInteractionNotAllowed, errSecInteractionRequired, errSecNoDefaultKeychain, errSecNotAvailable.
    for code in [-25308, -25315, -25307, -25291] {
        let e = keychain_error(code, "User interaction is not allowed.");
        let t = e.to_string();
        assert_eq!(e.exit_code(), 2, "{code}: {t}");
        assert!(t.contains("locked or unavailable") && t.contains("security unlock-keychain"), "{code}: {t}");
        assert!(t.contains("User interaction is not allowed."), "{code}: {t}");
    }
}

#[test]
fn a_denied_or_cancelled_keychain_prompt_is_a_refused_access_not_a_locked_keychain() {
    // errSecUserCanceled, errSecAuthFailed.
    for code in [-128, -25293] {
        let e = keychain_error(code, "The user name or passphrase you entered is not correct.");
        let t = e.to_string();
        assert_eq!(e.exit_code(), 2, "{code}: {t}");
        assert!(t.contains("refused access") && t.contains("denied or cancelled"), "{code}: {t}");
        assert!(!t.contains("locked") && !t.contains("unlock-keychain"), "{code}: {t}");
        assert!(t.contains("The user name or passphrase you entered is not correct."), "{code}: {t}");
    }
}

#[test]
fn any_other_keychain_failure_is_a_refusal_naming_the_os_text() {
    let e = keychain_error(-50, "One or more parameters passed to a function were not valid.");
    let t = e.to_string();
    assert_eq!(e.exit_code(), 2, "{t}");
    assert!(t.starts_with("the login Keychain refused: "), "{t}");
    assert!(!t.contains("unlock-keychain"), "{t}");
}

// ---- the warning ------------------------------------------------------------------------------------------

#[test]
fn the_readable_by_the_agent_warning_is_for_the_file_store_only() {
    let w = secret_location_warning(StoreKind::File, "/home/u/.config/restact/grants/agent.toml").unwrap();
    assert!(w.contains("may be able to read") && w.contains("/home/u/.config/restact/grants/agent.toml"), "{w}");
    assert_eq!(secret_location_warning(StoreKind::Keychain, "/home/u/.config/restact/grants"), None);
}
