//! restact#508 / ADR-0125 D1: the lock logic against an injected probe (design case 8).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::ok_expect)]

use super::{acquire_offline, acquire_server, FlockProbe, LockProbe, ServerLock};
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

struct Unsupported;
impl LockProbe for Unsupported {
    fn try_lock_exclusive(&self, _f: &File) -> io::Result<bool> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

struct Busy;
impl LockProbe for Busy {
    fn try_lock_exclusive(&self, _f: &File) -> io::Result<bool> {
        Ok(false)
    }
}

fn lock_file(dir: &Path) -> std::path::PathBuf {
    dir.join("locks").join("data-dir.lock")
}

fn holder(dir: &Path) -> String {
    let t = std::fs::read_to_string(lock_file(dir)).unwrap();
    serde_json::from_str::<serde_json::Value>(t.trim()).unwrap()["holder"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn server_serves_unlocked_with_one_warning_when_the_filesystem_cannot_lock() {
    let d = tempfile::tempdir().unwrap();
    match acquire_server(d.path(), &Unsupported) {
        Ok(ServerLock::Unlocked { warning }) => {
            // The integration tests look for this literal; keep the two in step.
            assert!(
                warning.starts_with("cannot lock data directory "),
                "warning keeps its stable prefix: {warning}"
            );
            assert!(warning.starts_with(super::CANNOT_LOCK_PREFIX));
            assert!(
                warning.contains(&d.path().display().to_string()),
                "warning names the directory: {warning}"
            );
        }
        Ok(ServerLock::Held(_)) => panic!("a probe that cannot lock must not report Held"),
        Err(e) => panic!("the server must warn and serve, not refuse: {e}"),
    }
}

#[test]
fn offline_command_exits_3_when_the_filesystem_cannot_lock() {
    let d = tempfile::tempdir().unwrap();
    for cmd in ["checkpoint", "restore", "reown"] {
        let e = acquire_offline(d.path(), cmd, &Unsupported)
            .err()
            .expect("must refuse");
        assert_eq!(
            e.exit_code(),
            3,
            "{cmd}: cannot prove the directory is free"
        );
    }
}

#[test]
fn offline_command_exits_6_when_the_directory_is_busy() {
    let d = tempfile::tempdir().unwrap();
    let e = acquire_offline(d.path(), "restore", &Busy)
        .err()
        .expect("must refuse");
    assert_eq!(e.exit_code(), 6);
}

#[test]
fn busy_server_boot_names_the_directory_and_the_recorded_holder() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("locks")).unwrap();
    std::fs::write(
        lock_file(d.path()),
        "{\"holder\":\"restore\",\"pid\":812,\"since\":1792512000,\"build\":\"restactd 0\"}\n",
    )
    .unwrap();
    let before = std::fs::read(lock_file(d.path())).unwrap();
    let msg = acquire_server(d.path(), &Busy)
        .err()
        .expect("busy must refuse")
        .to_string();
    assert!(msg.contains(&d.path().display().to_string()), "{msg}");
    assert!(
        msg.contains("restore") && msg.contains("812") && msg.contains("1792512000"),
        "{msg}"
    );
    assert_eq!(
        std::fs::read(lock_file(d.path())).unwrap(),
        before,
        "a refused process leaves the holder text alone"
    );
}

#[test]
fn unreadable_or_empty_holder_text_is_still_a_busy_directory_and_never_reads_as_server() {
    for content in ["", "{\"holder\":\"ser", "\u{0}\u{0}"] {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("locks")).unwrap();
        std::fs::write(lock_file(d.path()), content).unwrap();
        let msg = acquire_server(d.path(), &Busy)
            .err()
            .expect("flock decides: busy")
            .to_string();
        assert!(msg.contains(&d.path().display().to_string()), "{msg}");
        assert!(
            !msg.contains("(server"),
            "text that cannot be parsed must not be reported as `server`: {msg}"
        );
    }
}

#[test]
fn holder_text_walks_starting_server_stopping_in_place_through_the_locked_descriptor() {
    let d = tempfile::tempdir().unwrap();
    let ServerLock::Held(lock) = acquire_server(d.path(), &FlockProbe).ok().unwrap() else {
        panic!("real flock works on a tempdir")
    };
    assert_eq!(holder(d.path()), "starting");
    let ino = std::fs::metadata(lock_file(d.path())).unwrap().ino();
    lock.mark_serving();
    assert_eq!(holder(d.path()), "server");
    lock.mark_stopping();
    assert_eq!(holder(d.path()), "stopping");
    assert_eq!(
        std::fs::metadata(lock_file(d.path())).unwrap().ino(),
        ino,
        "rewritten in place: a rename would move the path off the locked inode"
    );
}

#[test]
fn real_flock_excludes_a_second_holder_until_the_first_drops() {
    let d = tempfile::tempdir().unwrap();
    let first = acquire_server(d.path(), &FlockProbe).ok().unwrap();
    assert!(
        acquire_server(d.path(), &FlockProbe).is_err(),
        "second server refused"
    );
    let off = acquire_offline(d.path(), "checkpoint", &FlockProbe)
        .err()
        .expect("offline command refused");
    assert_eq!(off.exit_code(), 6);
    drop(first);
    let lock = acquire_offline(d.path(), "restore", &FlockProbe)
        .ok()
        .expect("free once the holder dropped");
    assert_eq!(
        holder(d.path()),
        "restore",
        "an offline command writes its own name"
    );
    drop(lock);
}

/// A copy of the open file description held by a forked child (one that had not exec'd yet) must
/// not keep the directory locked once the holder drops.
#[test]
fn a_dropped_lock_frees_the_directory_while_a_child_holds_a_copy() {
    let d = tempfile::tempdir().unwrap();
    let Some(super::ServerLock::Held(first)) = acquire_server(d.path(), &FlockProbe).ok() else {
        panic!("the server takes the lock");
    };
    // A stdio descriptor survives exec, so the child keeps its copy for the whole test.
    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .stdin(std::process::Stdio::from(first.file.try_clone().unwrap()))
        .spawn()
        .expect("spawn sleep");
    drop(first);
    let free = acquire_offline(d.path(), "restore", &FlockProbe).is_ok();
    let _ = child.kill();
    let _ = child.wait();
    assert!(free, "the dropped lock left the directory held by the child's copy");
}

#[test]
fn busy_line_is_one_line_with_no_control_characters_whatever_the_holder_text_says() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("locks")).unwrap();
    let text = serde_json::json!({
        "holder": "x\ny\u{1b}[2Jz\u{7}\r\u{0}",
        "pid": 5, "since": 1792512000, "build": "b"
    });
    std::fs::write(lock_file(d.path()), format!("{text}\n")).unwrap();
    let msg = acquire_server(d.path(), &Busy).err().expect("busy").to_string();
    assert!(
        !msg.chars().any(char::is_control),
        "the busy line must hold no control character: {msg:?}"
    );
    let off = acquire_offline(d.path(), "restore", &Busy).err().expect("busy").to_string();
    assert!(!off.chars().any(char::is_control), "offline busy line too: {off:?}");
}

/// m-3: the holder text is read through the locked descriptor and capped at 4 KiB, so an
/// oversized file reads as an unknown holder and a valid line past the cap is never parsed.
#[test]
fn holder_text_is_capped_at_4_kib() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("locks")).unwrap();
    let mut text = " ".repeat(5000);
    text.push_str("{\"holder\":\"server\",\"pid\":812,\"since\":1}\n");
    std::fs::write(lock_file(d.path()), text).unwrap();
    let msg = acquire_server(d.path(), &Busy).err().expect("busy").to_string();
    assert!(msg.contains("unknown holder"), "{msg}");
}

/// m-3: a descriptor that is not a regular file yields no holder text and never blocks.
#[test]
fn holder_text_from_a_non_regular_descriptor_is_none() {
    let d = tempfile::tempdir().unwrap();
    let f = File::open(d.path()).unwrap(); // a directory
    assert!(super::read_holder_text(&f).is_none());
}
