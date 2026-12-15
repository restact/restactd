//! Mark every descriptor the process inherited close-on-exec, so a child that `exec`s this binary (the isolation
//! worker, the compile child, the boot probe child) does not carry one across confinement. Landlock never
//! revokes an open descriptor (ADR-0177, ADR-0119 D7).
//!
//! The step only marks; it never closes, so the server's own use of a descriptor is unchanged and only its
//! children lose it. It is idempotent.

use std::fmt;
use std::io;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};

/// Why the step could not mark the inherited descriptors. The caller refuses to start: a child would inherit them.
#[derive(Debug)]
pub enum InheritedFdsError {
    /// `close_range` failed with an errno other than `ENOSYS`/`EINVAL`.
    CloseRange(io::Error),
    /// The descriptor directory the fallback walks could not be read (for example `/proc` is not mounted).
    WalkDir(PathBuf, io::Error),
    /// Marking one listed descriptor failed.
    Mark(RawFd, io::Error),
}

impl fmt::Display for InheritedFdsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InheritedFdsError::CloseRange(e) => write!(f, "close_range(CLOSE_RANGE_CLOEXEC) failed: {e}"),
            InheritedFdsError::WalkDir(dir, e) => {
                write!(f, "cannot list the inherited descriptors ({}): {e}", dir.display())
            }
            InheritedFdsError::Mark(fd, e) => write!(f, "cannot mark descriptor {fd} close-on-exec: {e}"),
        }
    }
}

impl std::error::Error for InheritedFdsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            InheritedFdsError::CloseRange(e) | InheritedFdsError::WalkDir(_, e) | InheritedFdsError::Mark(_, e) => {
                Some(e)
            }
        }
    }
}

#[cfg(target_os = "linux")]
const WALK_DIR: &str = "/proc/self/fd";
#[cfg(target_os = "macos")]
const WALK_DIR: &str = "/dev/fd";
/// No descriptor directory is known for this platform, so the step refuses instead of guessing one.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const WALK_DIR: &str = "";

/// Mark every descriptor numbered 3 or higher close-on-exec: `close_range` first, then the directory walk on a
/// kernel that lacks it. Call it first thing at startup, before any thread or descriptor exists.
pub fn mark_inherited_fds_cloexec() -> Result<(), InheritedFdsError> {
    mark_inherited_fds_cloexec_with(kernel_close_range, Path::new(WALK_DIR))
}

/// The decision of [`mark_inherited_fds_cloexec`] with `close_range` and the walk directory injected. `close_range`
/// runs once: success ends the step; `ENOSYS` (before Linux 5.9), `EINVAL` (before 5.11, no `CLOEXEC` flag) or
/// `EPERM` (a seccomp profile that denies the syscall) runs the walk of `walk_dir`, which gives the same guarantee;
/// any other errno is an error.
pub fn mark_inherited_fds_cloexec_with(
    close_range: impl FnOnce() -> io::Result<()>,
    walk_dir: &Path,
) -> Result<(), InheritedFdsError> {
    match close_range() {
        Ok(()) => Ok(()),
        Err(e) if matches!(e.raw_os_error(), Some(n) if n == libc::ENOSYS || n == libc::EINVAL || n == libc::EPERM) => {
            walk(walk_dir)
        }
        Err(e) => Err(InheritedFdsError::CloseRange(e)),
    }
}

/// `close_range(3, ~0, CLOSE_RANGE_CLOEXEC)`. Only Linux has it; elsewhere the walk is the method.
fn kernel_close_range() -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        sys(Op::CloseRange)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(io::Error::from_raw_os_error(libc::ENOSYS))
    }
}

/// Set `FD_CLOEXEC` on every listed descriptor from 3 up. The listing is read completely before any descriptor is
/// marked, so the directory's own descriptor is closed by then and its entry, which `EBADF` reports, is skipped.
fn walk(dir: &Path) -> Result<(), InheritedFdsError> {
    let walk_err = |e: io::Error| InheritedFdsError::WalkDir(dir.to_path_buf(), e);
    if dir.as_os_str().is_empty() {
        return Err(walk_err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no descriptor directory is known for this platform",
        )));
    }
    let mut listed = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(walk_err)? {
        let entry = entry.map_err(walk_err)?;
        if let Some(fd) = entry.file_name().to_str().and_then(|n| n.parse::<RawFd>().ok()) {
            if fd >= 3 {
                listed.push(fd);
            }
        }
    }
    for fd in listed {
        match sys(Op::Mark(fd)) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(libc::EBADF) => {}
            Err(e) => return Err(InheritedFdsError::Mark(fd, e)),
        }
    }
    Ok(())
}

enum Op {
    #[cfg(target_os = "linux")]
    CloseRange,
    Mark(RawFd),
}

/// The step's only `unsafe`: both operations are integer-only syscalls, so they share one reviewed site. A new arm
/// needs its own sentence in the SAFETY comment and a review.
#[allow(unsafe_code)]
fn sys(op: Op) -> io::Result<()> {
    // SAFETY: each arm passes plain integers to a syscall that reads and writes no memory of this process.
    // `close_range` with `CLOSE_RANGE_CLOEXEC` and `fcntl(F_SETFD)` only set the close-on-exec flag, never close a
    // descriptor, so none the process owns is invalidated. A number that is not open (the walk's own directory
    // descriptor, closed before this runs) answers `EBADF` and nothing else happens.
    let r = unsafe {
        match op {
            #[cfg(target_os = "linux")]
            Op::CloseRange => {
                libc::syscall(libc::SYS_close_range, 3 as libc::c_uint, !0 as libc::c_uint, libc::CLOSE_RANGE_CLOEXEC)
                    as libc::c_int
            }
            Op::Mark(fd) => {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags < 0 {
                    -1
                } else if flags & libc::FD_CLOEXEC != 0 {
                    // Already close-on-exec: not written again, which also leaves a descriptor the platform
                    // guards (macOS) alone.
                    0
                } else {
                    libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC)
                }
            }
        }
    };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
