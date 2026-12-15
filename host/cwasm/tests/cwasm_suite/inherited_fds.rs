//! restactd#1638: the startup step that marks every inherited descriptor close-on-exec, so a worker, the compile
//! child and the boot probe child (all `exec` of this binary) do not carry one across Landlock, which never
//! revokes an open descriptor.
//!
//! The API under test (`restact_cwasm::inherited_fds`):
//!
//! - `mark_inherited_fds_cloexec() -> Result<(), InheritedFdsError>`: `close_range(3, !0, CLOSE_RANGE_CLOEXEC)`
//!   first; on `ENOSYS`, `EINVAL` or `EPERM` the walk of `/proc/self/fd` (`/dev/fd` on macOS); any other errno, or a walk
//!   that cannot read its directory, is an error.
//! - `mark_inherited_fds_cloexec_with(close_range, walk_dir) -> Result<(), InheritedFdsError>`: the same decision
//!   with the `close_range` result and the walk directory injected. `close_range` is
//!   `impl FnOnce() -> std::io::Result<()>` and is called exactly once.
//! - The walk sets `FD_CLOEXEC` on each entry numbered 3 or higher, never closes one, and skips the descriptor
//!   its own directory listing holds. `InheritedFdsError` implements `Display` and `std::error::Error`.
//!
//! The injected-walk cases share one process and mark descriptors, so they run one at a time. The production
//! entry point marks every descriptor from 3 up in its process, so it runs in a child process of this binary
//! (see `production_entry_point_marks_every_descriptor_from_three_up`) and never touches a sibling test's fixtures.

use restact_cwasm::inherited_fds::{mark_inherited_fds_cloexec, mark_inherited_fds_cloexec_with, InheritedFdsError};
use rustix::fs::{open, Mode, OFlags};
use rustix::io::{fcntl_getfd, Errno, FdFlags};
use rustix::stdio::{stderr, stdin, stdout};
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner())
}

/// An open descriptor that a child would inherit: no `O_CLOEXEC`.
fn inheritable() -> OwnedFd {
    let fd = open("/dev/null", OFlags::RDONLY, Mode::empty()).unwrap();
    assert!(!is_cloexec(fd.as_fd()), "the fixture descriptor must start inheritable");
    fd
}

fn is_cloexec(fd: impl AsFd) -> bool {
    fcntl_getfd(fd).unwrap().contains(FdFlags::CLOEXEC)
}

/// A directory whose entries are named like `/proc/self/fd`'s, one per number.
struct FakeFdDir(PathBuf);

impl FakeFdDir {
    fn with(numbers: &[i32]) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "restact-cwasm-fds-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for n in numbers {
            std::fs::write(dir.join(n.to_string()), b"").unwrap();
        }
        FakeFdDir(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for FakeFdDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn errno(e: Errno) -> io::Result<()> {
    Err(io::Error::from_raw_os_error(e.raw_os_error()))
}

fn missing_dir() -> PathBuf {
    std::env::temp_dir().join(format!("restact-cwasm-no-such-dir-{}", std::process::id()))
}

#[test]
fn walk_marks_without_closing_preserves_stdio_and_skips_on_close_range_success() {
    let _g = serial();

    // Listed fd is marked CLOEXEC without closing.
    let fd = inheritable();
    let dir = FakeFdDir::with(&[fd.as_raw_fd()]);
    mark_inherited_fds_cloexec_with(|| errno(Errno::NOSYS), dir.path()).unwrap();
    assert!(is_cloexec(&fd), "the walk left a listed descriptor inheritable");
    assert!(fcntl_getfd(&fd).is_ok(), "the walk closed a descriptor; it must only mark");

    // Descriptors below 3 keep their flags.
    let flags = || [fcntl_getfd(stdin()).unwrap(), fcntl_getfd(stdout()).unwrap(), fcntl_getfd(stderr()).unwrap()];
    let before = flags();
    let std_dir = FakeFdDir::with(&[0, 1, 2]);
    mark_inherited_fds_cloexec_with(|| errno(Errno::NOSYS), std_dir.path()).unwrap();
    assert_eq!(before, flags(), "stdin, stdout and stderr keep their flags");

    // Successful close_range skips the walk (even with missing walk dir).
    let fd2 = inheritable();
    let dir2 = FakeFdDir::with(&[fd2.as_raw_fd()]);
    mark_inherited_fds_cloexec_with(|| Ok(()), dir2.path()).unwrap();
    assert!(!is_cloexec(&fd2), "close_range reported success, so the walk must not have run");
    // A walk directory that does not exist is not consulted either.
    mark_inherited_fds_cloexec_with(|| Ok(()), &missing_dir()).unwrap();
}

#[test]
fn close_range_errno_fallback_and_error_matrix() {
    let _g = serial();

    // ENOSYS, EINVAL, EPERM call close_range once and fall back to the walk.
    for (label, e) in [("ENOSYS", Errno::NOSYS), ("EINVAL", Errno::INVAL), ("EPERM", Errno::PERM)] {
        let fd = inheritable();
        let dir = FakeFdDir::with(&[fd.as_raw_fd()]);
        let mut calls = 0;
        mark_inherited_fds_cloexec_with(
            || {
                calls += 1;
                errno(e)
            },
            dir.path(),
        )
        .unwrap_or_else(|err| panic!("{label} must fall back cleanly: {err}"));
        assert_eq!(calls, 1, "{label}: close_range called once");
        assert!(is_cloexec(&fd), "{label}: walk must mark listed fd");
    }

    // Any other errno is an error and runs no walk.
    for e in [Errno::BADF, Errno::NOMEM, Errno::INTR, Errno::FAULT] {
        let fd = inheritable();
        let dir = FakeFdDir::with(&[fd.as_raw_fd()]);
        let r: Result<(), InheritedFdsError> = mark_inherited_fds_cloexec_with(|| errno(e), dir.path());
        assert!(r.is_err(), "{e:?} must be an error, not a fallback");
        assert!(!is_cloexec(&fd), "{e:?}: no walk may run after an errno that is not ENOSYS, EINVAL or EPERM");
    }

    // Missing walk dir after ENOSYS/EINVAL returns a non-empty error.
    for e in [Errno::NOSYS, Errno::INVAL] {
        let r = mark_inherited_fds_cloexec_with(|| errno(e), &missing_dir());
        let err = r.expect_err("with no close_range and no walk directory the step must fail, never pass silently");
        assert!(!err.to_string().is_empty());
    }
}

/// The real listing holds one descriptor of its own while it is read; the walk must neither fail on it nor trip
/// over it once it is closed.
#[test]
fn real_proc_walk_marks_descriptors_from_three_up() {
    let _g = serial();

    #[cfg(target_os = "linux")]
    {
        let fd = inheritable();
        mark_inherited_fds_cloexec_with(|| errno(Errno::NOSYS), Path::new("/proc/self/fd")).unwrap();
        assert!(is_cloexec(&fd));
    }
}

/// The production entry point on the running kernel (restactd#1638). It marks every descriptor from 3 up in the whole process,
/// which would race the fixtures of every sibling test in this binary, so the body runs in a fresh process of this
/// same binary and the parent insists that exactly that one test ran and passed.
#[test]
fn production_entry_point_marks_every_descriptor_from_three_up() {
    let exe = std::env::current_exe().unwrap();
    let name =
        format!("{}::production_entry_point_child", module_path!().split_once("::").map_or("", |(_, rest)| rest));
    let out =
        std::process::Command::new(exe).args(["--exact", &name, "--ignored", "--test-threads=1"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "the child run failed:\n{stdout}\n{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.contains("1 passed"), "the child must run exactly the one test, got:\n{stdout}");
}

#[test]
#[ignore = "runs only as the child of production_entry_point_marks_every_descriptor_from_three_up"]
fn production_entry_point_child() {
    let _g = serial();
    let a = open("/dev/null", OFlags::RDONLY, Mode::empty()).unwrap();
    let b = open("/dev/null", OFlags::WRONLY, Mode::empty()).unwrap();
    for fd in [&a, &b] {
        assert!(!fcntl_getfd(fd).unwrap().contains(FdFlags::CLOEXEC), "the fixture must start inheritable");
    }
    let std_before = [fcntl_getfd(stdin()).unwrap(), fcntl_getfd(stdout()).unwrap(), fcntl_getfd(stderr()).unwrap()];
    mark_inherited_fds_cloexec().unwrap();
    for fd in [&a, &b] {
        assert!(fcntl_getfd(fd).unwrap().contains(FdFlags::CLOEXEC), "an inherited descriptor stayed inheritable");
    }
    assert_eq!(
        std_before,
        [fcntl_getfd(stdin()).unwrap(), fcntl_getfd(stdout()).unwrap(), fcntl_getfd(stderr()).unwrap()]
    );
    mark_inherited_fds_cloexec().expect("idempotent: a second call (the embedder's run) succeeds");
}
