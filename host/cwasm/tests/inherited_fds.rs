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
//! Every test shares one process and the walk marks every descriptor from 3 up, so they run one at a time.
//! Run with `cargo test -p restact-cwasm --test inherited_fds`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact_cwasm::inherited_fds::{mark_inherited_fds_cloexec_with, InheritedFdsError};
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
        let dir = std::env::temp_dir().join(format!("restact-cwasm-fds-{}-{:?}", std::process::id(), std::thread::current().id()));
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
fn the_walk_marks_a_listed_descriptor_close_on_exec() {
    let _g = serial();
    let fd = inheritable();
    let dir = FakeFdDir::with(&[fd.as_raw_fd()]);
    mark_inherited_fds_cloexec_with(|| errno(Errno::NOSYS), dir.path()).unwrap();
    assert!(is_cloexec(&fd), "the walk left a listed descriptor inheritable");
}

#[test]
fn the_walk_marks_without_closing() {
    let _g = serial();
    let fd = inheritable();
    let dir = FakeFdDir::with(&[fd.as_raw_fd()]);
    mark_inherited_fds_cloexec_with(|| errno(Errno::NOSYS), dir.path()).unwrap();
    assert!(fcntl_getfd(&fd).is_ok(), "the walk closed a descriptor; it must only mark");
}

#[test]
fn the_walk_leaves_descriptors_below_three_alone() {
    let _g = serial();
    let flags = || [fcntl_getfd(stdin()).unwrap(), fcntl_getfd(stdout()).unwrap(), fcntl_getfd(stderr()).unwrap()];
    let before = flags();
    let dir = FakeFdDir::with(&[0, 1, 2]);
    mark_inherited_fds_cloexec_with(|| errno(Errno::NOSYS), dir.path()).unwrap();
    assert_eq!(before, flags(), "stdin, stdout and stderr keep their flags");
}

#[test]
fn a_successful_close_range_skips_the_walk() {
    let _g = serial();
    let fd = inheritable();
    let dir = FakeFdDir::with(&[fd.as_raw_fd()]);
    mark_inherited_fds_cloexec_with(|| Ok(()), dir.path()).unwrap();
    assert!(!is_cloexec(&fd), "close_range reported success, so the walk must not have run");
    // A walk directory that does not exist is not consulted either.
    mark_inherited_fds_cloexec_with(|| Ok(()), &missing_dir()).unwrap();
}

#[test]
fn close_range_called_once_and_enosys_runs_the_walk() {
    let _g = serial();
    let fd = inheritable();
    let dir = FakeFdDir::with(&[fd.as_raw_fd()]);
    let mut calls = 0;
    mark_inherited_fds_cloexec_with(
        || {
            calls += 1;
            errno(Errno::NOSYS)
        },
        dir.path(),
    )
    .unwrap();
    assert_eq!(calls, 1);
    assert!(is_cloexec(&fd));
}

#[test]
fn einval_runs_the_walk() {
    let _g = serial();
    let fd = inheritable();
    let dir = FakeFdDir::with(&[fd.as_raw_fd()]);
    mark_inherited_fds_cloexec_with(|| errno(Errno::INVAL), dir.path()).unwrap();
    assert!(is_cloexec(&fd), "a kernel with close_range but without the CLOEXEC flag answers EINVAL");
}

#[test]
fn eperm_runs_the_walk() {
    let _g = serial();
    let fd = inheritable();
    let dir = FakeFdDir::with(&[fd.as_raw_fd()]);
    mark_inherited_fds_cloexec_with(|| errno(Errno::PERM), dir.path()).unwrap();
    assert!(is_cloexec(&fd), "a seccomp profile that denies close_range answers EPERM; the walk gives the same guarantee");
}

#[test]
fn any_other_errno_is_an_error_and_runs_no_walk() {
    let _g = serial();
    for e in [Errno::BADF, Errno::NOMEM, Errno::INTR, Errno::FAULT] {
        let fd = inheritable();
        let dir = FakeFdDir::with(&[fd.as_raw_fd()]);
        let r: Result<(), InheritedFdsError> = mark_inherited_fds_cloexec_with(|| errno(e), dir.path());
        assert!(r.is_err(), "{e:?} must be an error, not a fallback");
        assert!(!is_cloexec(&fd), "{e:?}: no walk may run after an errno that is not ENOSYS, EINVAL or EPERM");
    }
}

#[test]
fn a_missing_walk_directory_is_an_error_after_enosys_and_einval() {
    let _g = serial();
    for e in [Errno::NOSYS, Errno::INVAL] {
        let r = mark_inherited_fds_cloexec_with(|| errno(e), &missing_dir());
        let err = r.expect_err("with no close_range and no walk directory the step must fail, never pass silently");
        assert!(!err.to_string().is_empty());
    }
}

/// The real listing holds one descriptor of its own while it is read; the walk must neither fail on it nor trip
/// over it once it is closed.
#[cfg(target_os = "linux")]
#[test]
fn the_walk_over_the_real_proc_listing_marks_and_succeeds() {
    let _g = serial();
    let fd = inheritable();
    mark_inherited_fds_cloexec_with(|| errno(Errno::NOSYS), Path::new("/proc/self/fd")).unwrap();
    assert!(is_cloexec(&fd));
}
