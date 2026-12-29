//! Grant contexts: PKCE, the record, and the file store (names, modes, symlinks, no secret in
//! Debug, config.toml stays readable by an older binary).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::grant_support::*;
use restact::grant::{s256_challenge, FileStore, GrantRecord, Pkce, Secret, SecretStore, StoreKind, GRANT_FORMAT};
use std::os::unix::fs::{symlink, PermissionsExt};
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

#[test]
fn pkce_rfc_vector_and_fresh_generation() {
    assert_eq!(
        s256_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
    assert_eq!(
        Pkce::from_verifier("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk").challenge,
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );

    let (a, b) = (Pkce::generate().unwrap(), Pkce::generate().unwrap());
    let v = a.verifier.expose();
    assert_eq!(v.len(), 43);
    assert!(v.chars().all(|c| c.is_ascii_alphanumeric() || "-._~".contains(c)), "{v}");
    assert_ne!(v, b.verifier.expose());
    assert_eq!((a.challenge.as_str(), a.challenge.len()), (challenge_of(v).as_str(), 43));
}

#[test]
fn grant_file_paths_dot_names_escapes_and_id_validation() {
    let d = Dir::new("names");
    let s = FileStore::new(&d.config());
    assert_eq!(s.dir(), d.grants());
    assert_eq!(s.path("agent").unwrap(), d.grants().join("agent.toml"));
    assert_eq!(s.lock_path("agent").unwrap(), d.grants().join("agent.lock"));

    for name in [".", "..", "...", ".hidden"] {
        let p = s.path(name).unwrap();
        assert_eq!(
            (p.parent().unwrap(), p.file_name().unwrap().to_str().unwrap()),
            (d.grants().as_path(), format!("{name}.toml").as_str()),
            "{name}"
        );
        assert_eq!(s.lock_path(name).unwrap().parent().unwrap(), d.grants().as_path(), "{name}");
    }
    for bad in ["", "a/b", "../x", "a\\b", "a\0b", &"x".repeat(65)] {
        assert!(s.path(bad).is_err() && s.lock_path(bad).is_err(), "{bad:?}");
    }
    assert!(!restact::grant::valid_grant_id(".") && !restact::grant::valid_grant_id(".."));
    assert!(restact::grant::valid_grant_id("g.1") && restact::grant::valid_grant_id("..g"));
}

#[test]
fn grant_file_save_atomic_replace_delete_and_record_toml() {
    let d = Dir::new("save");
    let s = FileStore::new(&d.config());
    let r = record(SECRET0);
    s.save("agent", &r).unwrap();
    assert_eq!(std::fs::metadata(d.grants()).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(std::fs::metadata(d.grant_file("agent")).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!((s.load("agent").unwrap(), s.load("other").unwrap()), (Some(r.clone()), None));

    // Atomic replace leaves no temp file.
    s.save("agent", &record("two-secret")).unwrap();
    let files: Vec<_> =
        std::fs::read_dir(d.grants()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(files, vec!["agent.toml".to_string()]);
    let txt = std::fs::read_to_string(d.grant_file("agent")).unwrap();
    assert!(txt.contains("two-secret") && !txt.contains(SECRET0));

    // Delete & idempotent delete.
    s.delete("agent").unwrap();
    assert!(!d.grant_file("agent").exists());
    s.delete("agent").unwrap();

    // Record TOML round-trip & ended flag.
    let text = r.to_toml();
    for key in [
        "format = 1",
        "url =",
        "grant_id =",
        "actor =",
        "subject =",
        "read_only =",
        "expires_at =",
        "label =",
        "store = \"file\"",
        "secret =",
    ] {
        assert!(text.contains(key), "missing {key}");
    }
    assert!(!text.contains("ended") && GrantRecord::parse(&text).unwrap() == r);
    let mut ended = r;
    ended.ended = true;
    assert!(ended.to_toml().contains("ended = true"));
}

#[test]
fn a_visible_save_is_read_before_its_sync_and_a_late_or_missing_sync_keeps_the_newest_record() {
    let d = Dir::new("visible");
    let s = FileStore::new(&d.config());
    let secret = |st: &FileStore| st.load("agent").unwrap().unwrap().secret.unwrap().expose().to_string();
    s.save("agent", &record("s0")).unwrap();

    // A refresh renames s1 into place and releases the lock. The next command takes the lock and
    // reads s1 before the first one syncs, then rotates to s2; the first one's late sync keeps s2.
    let first = s.save_visible("agent", &record("s1")).unwrap();
    let next = FileStore::new(&d.config());
    let held = next.lock("agent", Duration::ZERO).unwrap();
    assert_eq!(secret(&next), "s1", "the next command reads the secret the first one saved");
    let second = next.save_visible("agent", &record("s2")).unwrap();
    drop(held);
    second.finish().unwrap();
    first.finish().unwrap();
    assert_eq!(secret(&s), "s2", "a late sync never brings back an older secret");

    // A process that dies between the release and its sync leaves the record it renamed: every
    // later reader sees s3, mode 0600, and no temporary file is left in the directory.
    let dead = s.save_visible("agent", &record("s3")).unwrap();
    drop(dead);
    assert_eq!(secret(&FileStore::new(&d.config())), "s3");
    let mode = std::fs::metadata(d.grant_file("agent")).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let mut names: Vec<String> =
        std::fs::read_dir(d.grants()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    assert_eq!(names, ["agent.lock", "agent.toml"]);

    // A rename that fails leaves the old record and no temporary file.
    std::fs::create_dir_all(d.grants().join("busy.toml").join("x")).unwrap();
    assert!(s.save_visible("busy", &record("s4")).is_err());
    let left: Vec<String> = std::fs::read_dir(d.grants())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn grant_file_load_refuses_bad_mode_symlink_dir_oversize_and_extra_fields() {
    let d = Dir::new("badload");
    let s = FileStore::new(&d.config());
    s.save("agent", &record(SECRET0)).unwrap();
    for mode in [0o644, 0o640, 0o604, 0o660] {
        std::fs::set_permissions(d.grant_file("agent"), std::fs::Permissions::from_mode(mode)).unwrap();
        let e = s.load("agent").unwrap_err().to_string();
        assert!(e.contains("chmod") && !e.contains(SECRET0), "{mode:o}: {e}");
    }

    s.save("real", &record(SECRET0)).unwrap();
    symlink(d.grant_file("real"), d.grant_file("link")).unwrap();
    assert!(s.load("link").unwrap_err().to_string().contains("symlink"));
    std::fs::create_dir(d.grant_file("dir")).unwrap();
    assert!(s.load("dir").unwrap_err().to_string().contains("regular file"));

    write_grant_file(&d, "big", &format!("{}\n# {}", record_toml("http://127.0.0.1:1", "x"), "a".repeat(1 << 20)));
    assert!(s.load("big").is_err());
    write_grant_file(&d, "extra", &format!("{}mystery = 1\n", record_toml("http://127.0.0.1:1", "x")));
    assert!(s.load("extra").is_err());
}

#[test]
fn grant_locks_debug_redaction_and_config_compat() {
    // Lock contention, timeout message, relock, and delete waiting on lock without unlinking lock file.
    let d = Dir::new("lock");
    let s = FileStore::new(&d.config());
    s.save("agent", &record(SECRET0)).unwrap();
    let held = s.lock("agent", Duration::from_secs(1)).unwrap();
    let t0 = std::time::Instant::now();
    let e = s.lock("agent", Duration::from_millis(400)).err().expect("second lock fails");
    assert!(t0.elapsed() >= Duration::from_millis(350));
    assert!(
        e.exit_code() == 2
            && e.to_string().contains("agent")
            && e.to_string().contains(&d.grants().join("agent.lock").display().to_string()),
        "{e}"
    );

    let s2 = s.clone();
    let th = std::thread::spawn(move || s2.delete("agent"));
    std::thread::sleep(Duration::from_millis(300));
    assert!(d.grant_file("agent").exists(), "delete waited while lock held");
    drop(held);
    th.join().unwrap().unwrap();
    assert!(!d.grant_file("agent").exists() && d.grants().join("agent.lock").exists());

    drop(s.lock("agent", Duration::from_secs(1)).unwrap());
    drop(s.lock("agent", Duration::from_secs(1)).unwrap());

    // Debug never shows secrets.
    assert!(!format!("{:?}", record("record-secret-xyz")).contains("record-secret-xyz"));
    assert!(!format!("{:?}", Secret::new("raw-secret-xyz")).contains("raw-secret-xyz"));
    let p = Pkce::generate().unwrap();
    assert!(!format!("{p:?}").contains(p.verifier.expose()));

    // config.toml stays compatible with older binaries & credentials.toml is untouched.
    let dc = Dir::new("compat");
    write_grant_context(&dc, "agent", "http://127.0.0.1:9", SECRET0);
    let text = std::fs::read_to_string(dc.config()).unwrap();
    assert_eq!(restact::config::ConfigFile::parse(&text).unwrap().contexts["agent"].url, "http://127.0.0.1:9");
    assert!(
        !text.to_lowercase().contains("grant") && !text.contains(SECRET0) && !dc.0.join("credentials.toml").exists()
    );
}
