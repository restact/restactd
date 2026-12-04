//! Grant contexts: PKCE, the record, and the file store (names, modes, symlinks, no secret in
//! Debug, config.toml stays readable by an older binary).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod grant_support;

use grant_support::*;
use restact::grant::{
    s256_challenge, FileStore, GrantRecord, Pkce, Secret, SecretStore, StoreKind, GRANT_FORMAT,
};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::time::Duration;

fn record(secret: &str) -> GrantRecord {
    GrantRecord {
        format: GRANT_FORMAT,
        url: "http://127.0.0.1:1".into(),
        grant_id: GRANT_ID.into(),
        actor: ACTOR.into(),
        subject: SUBJECT.into(),
        read_only: true,
        expires_at: now() + 3600,
        label: Some("agent".into()),
        store: StoreKind::File,
        ended: false,
        secret: Some(Secret::new(secret)),
    }
}

// ---- PKCE -------------------------------------------------------------------------------------

#[test]
fn pkce_matches_the_rfc_7636_vector() {
    assert_eq!(
        s256_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
    let p = Pkce::from_verifier("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk");
    assert_eq!(p.challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
}

#[test]
fn a_generated_verifier_is_43_unreserved_characters_and_fresh_each_time() {
    let a = Pkce::generate().unwrap();
    let b = Pkce::generate().unwrap();
    let v = a.verifier.expose();
    assert_eq!(v.len(), 43, "{v}");
    assert!(v.chars().all(|c| c.is_ascii_alphanumeric() || "-._~".contains(c)), "{v}");
    assert_ne!(v, b.verifier.expose());
    assert_eq!(a.challenge, challenge_of(v));
    assert_eq!(a.challenge.len(), 43);
}

// ---- names ------------------------------------------------------------------------------------

#[test]
fn the_file_is_the_context_name_plus_toml_beside_config() {
    let d = Dir::new("names");
    let s = FileStore::new(&d.config());
    assert_eq!(s.dir(), d.grants());
    assert_eq!(s.path("agent").unwrap(), d.grants().join("agent.toml"));
    assert_eq!(s.lock_path("agent").unwrap(), d.grants().join("agent.lock"));
}

#[test]
fn a_name_of_only_dots_stays_inside_the_directory() {
    let d = Dir::new("dots");
    let s = FileStore::new(&d.config());
    for name in [".", "..", "...", ".hidden"] {
        let p = s.path(name).unwrap();
        assert_eq!(p.parent().unwrap(), d.grants(), "{name}");
        assert_eq!(p.file_name().unwrap().to_str().unwrap(), format!("{name}.toml"));
        let l = s.lock_path(name).unwrap();
        assert_eq!(l.parent().unwrap(), d.grants(), "{name}");
    }
}

#[test]
fn a_name_that_could_leave_the_directory_is_refused() {
    let d = Dir::new("escape");
    let s = FileStore::new(&d.config());
    for name in ["", "a/b", "../x", "a\\b", "a\0b", &"x".repeat(65)] {
        assert!(s.path(name).is_err(), "{name:?}");
        assert!(s.lock_path(name).is_err(), "{name:?}");
    }
}

// ---- the file ---------------------------------------------------------------------------------

#[test]
fn save_creates_a_private_directory_and_file_and_load_reads_it_back() {
    let d = Dir::new("save");
    let s = FileStore::new(&d.config());
    let r = record(SECRET0);
    s.save("agent", &r).unwrap();
    let dm = std::fs::metadata(d.grants()).unwrap().permissions().mode() & 0o777;
    let fm = std::fs::metadata(d.grant_file("agent")).unwrap().permissions().mode() & 0o777;
    assert_eq!(dm, 0o700, "directory mode {dm:o}");
    assert_eq!(fm, 0o600, "file mode {fm:o}");
    assert_eq!(s.load("agent").unwrap(), Some(r));
    assert_eq!(s.load("other").unwrap(), None);
}

#[test]
fn save_replaces_the_file_atomically_and_leaves_no_temp_file() {
    let d = Dir::new("atomic");
    let s = FileStore::new(&d.config());
    s.save("agent", &record("one-secret")).unwrap();
    s.save("agent", &record("two-secret")).unwrap();
    let names: Vec<_> = std::fs::read_dir(d.grants())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["agent.toml".to_string()], "{names:?}");
    let text = std::fs::read_to_string(d.grant_file("agent")).unwrap();
    assert!(text.contains("two-secret") && !text.contains("one-secret"));
}

#[test]
fn load_refuses_a_file_other_users_can_read() {
    let d = Dir::new("mode");
    let s = FileStore::new(&d.config());
    s.save("agent", &record(SECRET0)).unwrap();
    for mode in [0o644, 0o640, 0o604, 0o660] {
        std::fs::set_permissions(d.grant_file("agent"), std::fs::Permissions::from_mode(mode)).unwrap();
        let e = s.load("agent").unwrap_err().to_string();
        assert!(e.contains("chmod"), "{mode:o}: {e}");
        assert!(!e.contains(SECRET0), "the refusal repeated the secret: {e}");
    }
}

#[test]
fn load_refuses_a_symlink_and_a_non_regular_file() {
    let d = Dir::new("symlink");
    let s = FileStore::new(&d.config());
    s.save("real", &record(SECRET0)).unwrap();
    symlink(d.grant_file("real"), d.grant_file("link")).unwrap();
    let e = s.load("link").unwrap_err().to_string();
    assert!(e.contains("symlink"), "{e}");
    std::fs::create_dir(d.grant_file("dir")).unwrap();
    let e = s.load("dir").unwrap_err().to_string();
    assert!(e.contains("regular file"), "{e}");
}

#[test]
fn load_refuses_a_file_larger_than_one_mebibyte_and_unknown_fields() {
    let d = Dir::new("shape");
    let s = FileStore::new(&d.config());
    write_grant_file(&d, "big", &format!("{}\n# {}", record_toml("http://127.0.0.1:1", "x"), "a".repeat(1 << 20)));
    assert!(s.load("big").is_err());
    write_grant_file(&d, "extra", &format!("{}mystery = 1\n", record_toml("http://127.0.0.1:1", "x")));
    assert!(s.load("extra").is_err());
}

#[test]
fn delete_removes_the_record_and_is_fine_when_there_is_none() {
    let d = Dir::new("delete");
    let s = FileStore::new(&d.config());
    s.save("agent", &record(SECRET0)).unwrap();
    s.delete("agent").unwrap();
    assert!(!d.grant_file("agent").exists());
    s.delete("agent").unwrap();
}

#[test]
fn a_record_round_trips_through_toml_with_the_fields_the_design_names() {
    let r = record(SECRET0);
    let text = r.to_toml();
    for key in [
        "format = 1", "url =", "grant_id =", "actor =", "subject =", "read_only =",
        "expires_at =", "label =", "store = \"file\"", "secret =",
    ] {
        assert!(text.contains(key), "missing {key} in {text}");
    }
    assert!(!text.contains("ended"), "ended is written only when set: {text}");
    assert_eq!(GrantRecord::parse(&text).unwrap(), r);
    let mut ended = r.clone();
    ended.ended = true;
    assert!(ended.to_toml().contains("ended = true"));
}

// ---- the lock ---------------------------------------------------------------------------------

#[test]
fn a_held_lock_makes_a_second_one_wait_and_then_fail_with_a_clear_message() {
    let d = Dir::new("lock");
    let s = FileStore::new(&d.config());
    s.save("agent", &record(SECRET0)).unwrap();
    let _held = s.lock("agent", Duration::from_secs(1)).unwrap();
    let t = std::time::Instant::now();
    let e = s.lock("agent", Duration::from_millis(400)).err().expect("a second lock must fail");
    assert!(t.elapsed() >= Duration::from_millis(350), "gave up after {:?}", t.elapsed());
    assert_eq!(e.exit_code(), 2);
    assert!(e.to_string().contains("agent"), "{e}");
}

#[test]
fn a_lock_timeout_names_the_context_and_the_lock_file() {
    let d = Dir::new("lockmsg");
    let s = FileStore::new(&d.config());
    let _held = s.lock("agent", Duration::from_secs(1)).unwrap();
    let e = s.lock("agent", Duration::from_millis(50)).err().expect("a second lock must fail").to_string();
    assert!(e.contains("agent") && e.contains(&d.grants().join("agent.lock").display().to_string()), "{e}");
}

#[test]
fn delete_waits_for_the_lock_and_never_unlinks_the_lock_file() {
    let d = Dir::new("dellock");
    let s = FileStore::new(&d.config());
    s.save("agent", &record(SECRET0)).unwrap();
    let held = s.lock("agent", Duration::from_secs(1)).unwrap();
    let s2 = s.clone();
    let t = std::thread::spawn(move || s2.delete("agent"));
    std::thread::sleep(Duration::from_millis(300));
    assert!(d.grant_file("agent").exists(), "delete ran while another process held the lock");
    drop(held);
    t.join().unwrap().unwrap();
    assert!(!d.grant_file("agent").exists());
    assert!(d.grants().join("agent.lock").exists(), "a later locker must meet the same inode");
}

#[test]
fn a_dropped_lock_can_be_taken_again() {
    let d = Dir::new("relock");
    let s = FileStore::new(&d.config());
    drop(s.lock("agent", Duration::from_secs(1)).unwrap());
    drop(s.lock("agent", Duration::from_secs(1)).unwrap());
}

// ---- no secret in Debug ---------------------------------------------------------------------------

#[test]
fn debug_never_shows_a_secret() {
    let r = record("record-secret-xyz");
    assert!(!format!("{r:?}").contains("record-secret-xyz"));
    assert!(!format!("{:?}", Secret::new("raw-secret-xyz")).contains("raw-secret-xyz"));
    let p = Pkce::generate().unwrap();
    assert!(!format!("{p:?}").contains(p.verifier.expose()));
}

// ---- config.toml compatibility --------------------------------------------------------------------

#[test]
fn a_grant_context_is_an_ordinary_context_entry_an_older_binary_can_read() {
    let d = Dir::new("compat");
    write_grant_context(&d, "agent", "http://127.0.0.1:9", SECRET0);
    let text = std::fs::read_to_string(d.config()).unwrap();
    // The strict file schema: only url and allow-plaintext, so nothing about a grant is in it.
    let cfg = restact::config::ConfigFile::parse(&text).unwrap();
    assert_eq!(cfg.contexts["agent"].url, "http://127.0.0.1:9");
    assert!(!text.to_lowercase().contains("grant") && !text.contains(SECRET0), "{text}");
    // And the credentials file is not where a grant's secret goes.
    assert!(!d.0.join("credentials.toml").exists());
}

#[test]
fn a_dot_segment_is_not_a_grant_id() {
    // "." and ".." are normalised out of a URL path, so the route would name another resource.
    assert!(!restact::grant::valid_grant_id("."));
    assert!(!restact::grant::valid_grant_id(".."));
    assert!(restact::grant::valid_grant_id("g.1"));
    assert!(restact::grant::valid_grant_id("..g"));
}
