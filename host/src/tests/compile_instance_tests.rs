//! The pieces an isolation host's compile pool is made of (ADR-0164 D4): lock files under the compile-cache root
//! that a scheduler and the workers share.
//!
//! Seams these cells name; the implementer owns their bodies and may rename them, keeping the behaviour:
//! - `compile_cache::slots::SlotFiles::new(dir: PathBuf, slots: usize)` and `acquire(&self, wait: Duration) ->
//!   Option<SlotGuard>`: a blocking poll (10 ms) for a non-blocking exclusive `flock` on one of
//!   `<dir>/compile-<i>.lock`, creating the file; the guard's drop frees it. This is how a worker takes a slot.
//! - `Scheduler::with_slot_files(slots, cpu_seconds, SlotFiles)`: the parent's scheduler, whose lease also holds a
//!   slot file for as long as it lives.
//!
//! Run with `cargo test -p restactd --lib compile_instance`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs::File;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use crate::compile_cache::sched::Scheduler;
use crate::compile_cache::slots::SlotFiles;
use crate::tests::kill_on_drop::SpawnOwned as _;

use crate::tests::compile_iso_tests::locked;

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> =
        std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap()
}

// ------------------------------------------------------------------------------------- slot files

#[test]
fn a_slot_guard_holds_one_lock_file_until_it_is_dropped() {
    let d = tempfile::tempdir().unwrap();
    let pool = SlotFiles::new(d.path().to_path_buf(), 2);
    let a = pool.acquire(Duration::from_millis(200)).expect("a free pool grants");
    let b = pool.acquire(Duration::from_millis(200)).expect("a second slot is free");
    assert_eq!(names(d.path()), ["compile-0.lock", "compile-1.lock"], "a pool of two is two files");
    assert!(locked(&d.path().join("compile-0.lock")) && locked(&d.path().join("compile-1.lock")));
    let t = Instant::now();
    assert!(pool.acquire(Duration::from_millis(150)).is_none(), "a full pool grants nothing within the wait");
    assert!(t.elapsed() >= Duration::from_millis(140), "it polled for the whole wait");
    drop(a);
    assert!(pool.acquire(Duration::from_millis(500)).is_some(), "a dropped guard frees its slot");
    drop(b);
}

#[test]
fn a_slot_held_by_another_pool_over_the_same_directory_blocks_this_one() {
    // The parent and every worker open the directory on their own.
    let d = tempfile::tempdir().unwrap();
    let parent = SlotFiles::new(d.path().to_path_buf(), 1);
    let worker = SlotFiles::new(d.path().to_path_buf(), 1);
    let g = parent.acquire(Duration::from_millis(100)).unwrap();
    assert!(worker.acquire(Duration::from_millis(150)).is_none());
    drop(g);
    assert!(worker.acquire(Duration::from_millis(500)).is_some());
}

#[test]
fn a_killed_holder_frees_its_slot() {
    let d = tempfile::tempdir().unwrap();
    let file = d.path().join("compile-0.lock");
    std::fs::write(&file, b"").unwrap();
    let mut holder = Command::new("flock")
        .arg("-x")
        .arg("-F") // no fork, so the owned process is the one that holds the lock
        .arg(&file)
        .args(["sleep", "30"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn_owned()
        .expect("util-linux flock");
    let end = Instant::now() + Duration::from_secs(5);
    while !locked(&file) {
        assert!(Instant::now() < end, "the holder never took the lock");
        std::thread::sleep(Duration::from_millis(10));
    }
    let pool = SlotFiles::new(d.path().to_path_buf(), 1);
    assert!(pool.acquire(Duration::from_millis(100)).is_none(), "held by another process");
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert!(pool.acquire(Duration::from_secs(2)).is_some(), "the kernel released the dead holder's lock");
}

#[test]
fn a_slot_descriptor_is_close_on_exec() {
    // A compile child that inherited it would keep the slot after its worker died.
    let d = tempfile::tempdir().unwrap();
    let pool = SlotFiles::new(d.path().to_path_buf(), 1);
    let _g = pool.acquire(Duration::from_millis(100)).unwrap();
    let out = Command::new("/bin/sh").arg("-c").arg("ls -l /proc/$$/fd").output().unwrap();
    let fds = String::from_utf8_lossy(&out.stdout);
    assert!(!fds.contains("compile-0.lock"), "a spawned child holds the slot descriptor:\n{fds}");
}

// --------------------------------------------------------------------------- the parent's scheduler

#[test]
fn a_parents_lease_holds_a_slot_file_a_worker_waits_on_and_the_other_way_round() {
    let d = tempfile::tempdir().unwrap();
    let sched = Scheduler::with_slot_files(1, 1, SlotFiles::new(d.path().to_path_buf(), 1));
    let worker = SlotFiles::new(d.path().to_path_buf(), 1);
    let rt = rt();

    let lease = rt.block_on(sched.acquire_priority()).expect("a free pool grants the parent");
    assert!(locked(&d.path().join("compile-0.lock")), "the parent's lease holds the slot file");
    assert!(worker.acquire(Duration::from_millis(150)).is_none(), "a slot the parent holds blocks a worker");
    drop(lease);
    let g = worker.acquire(Duration::from_millis(500)).expect("freed when the lease drops");

    let waited =
        rt.block_on(async { tokio::time::timeout(Duration::from_millis(300), sched.acquire_priority()).await });
    assert!(waited.is_err(), "a slot a worker holds blocks the parent's compile, though its own count is free");
    drop(g);
    let again = rt.block_on(async { tokio::time::timeout(Duration::from_secs(2), sched.acquire_priority()).await });
    assert!(matches!(again, Ok(Some(_))), "the parent proceeds once the worker lets go");
}

#[test]
fn a_reload_whose_slot_file_never_comes_answers_busy_and_hands_the_turn_on() {
    // A leaked count or a lost wakeup here would answer every compile on the host busy until restart.
    use crate::compile_cache::sched::Joined;
    let d = tempfile::tempdir().unwrap();
    let file = d.path().join("compile-0.lock");
    let sched = Scheduler::with_slot_files(1, 1, SlotFiles::new(d.path().to_path_buf(), 1));
    let held = SlotFiles::new(d.path().to_path_buf(), 1).acquire(Duration::from_millis(100)).unwrap();
    let rt = rt();
    let (a, b, _) = rt.block_on(async {
        tokio::join!(
            // First in line, with a deadline that leaves 0.75 s for the file.
            sched.join_reload("s", "ka", Some(Instant::now() + Duration::from_millis(1500))),
            sched.join_reload("t", "kb", Some(Instant::now() + Duration::from_secs(10))),
            // Freed well after ka's wait ends, so a stalled runtime cannot hand ka the file.
            async {
                tokio::time::sleep(Duration::from_millis(2000)).await;
                drop(held)
            },
        )
    });
    assert!(matches!(a, Joined::Busy), "no slot file within the wait is busy");
    let Joined::Run(lease, run) = b else { panic!("the turn the busy waiter gave back reaches the next key") };
    assert!(locked(&file), "and its run holds the freed slot file");
    drop(lease);
    drop(run);
    assert_eq!((sched.running(), locked(&file)), (0, false), "a run that ends releases both");
}

#[test]
fn two_schedulers_over_two_directories_never_contend() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let sa = Scheduler::with_slot_files(1, 1, SlotFiles::new(a.path().to_path_buf(), 1));
    let sb = Scheduler::with_slot_files(1, 1, SlotFiles::new(b.path().to_path_buf(), 1));
    let rt = rt();
    let _la = rt.block_on(sa.acquire_priority()).unwrap();
    let lb = rt.block_on(async { tokio::time::timeout(Duration::from_millis(500), sb.acquire_priority()).await });
    assert!(matches!(lb, Ok(Some(_))), "another instance's pool is its own");
}

#[test]
fn a_sweep_leaves_an_instance_whose_alive_file_it_cannot_open() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let id = "a".repeat(32);
    let slots = root.path().join("slots").join(&id);
    std::fs::create_dir_all(&slots).unwrap();
    let alive = slots.join("alive");
    let f = File::create(&alive).unwrap();
    f.set_modified(SystemTime::now() - Duration::from_secs(300)).unwrap();
    std::fs::set_permissions(&alive, std::fs::Permissions::from_mode(0o000)).unwrap();
    if File::open(&alive).is_ok() {
        return; // root ignores the mode, so the cell cannot make the file unreadable
    }
    let _mine = crate::compile_cache::instance::Instance::create(root.path()).unwrap();
    assert!(slots.is_dir(), "an alive file that cannot be opened is not proof its owner is dead");
}

#[test]
fn an_unusable_cache_root_refuses_with_the_path_and_the_fix() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("not-a-dir");
    std::fs::write(&root, b"").unwrap();
    let Err(e) = crate::compile_cache::instance::Instance::create(&root) else {
        panic!("a root that is a file cannot hold instances")
    };
    let m = e.to_string();
    assert!(
        m.contains(&root.display().to_string()) && m.contains("RESTACT_COMPILE_CACHE_DIR") && m.contains("flock"),
        "{m}"
    );
}
