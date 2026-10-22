//! One server per data directory (restact#508, ADR-0125 D1).
//!
//! A filesystem host holds a non-blocking exclusive `flock` on `<data-dir>/locks/data-dir.lock`
//! for its whole life; an offline command holds it while it works. The `flock` alone decides
//! whether the directory is free. The file's text is a single JSON line naming the holder, used
//! only to word a refusal. It is rewritten in place through the locked descriptor, never by
//! renaming a new file into place, because a rename would move the path to an inode the lock is
//! not on.
//!
//! The process-isolation worker, an in-memory host and a PostgreSQL host never reach this module.
//! Workers keep the lock held by inheriting the descriptor ([`DataDirLock::inherit_across_exec`]);
//! a `flock` belongs to the open file description, so it is released only when the parent and
//! every worker have exited.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// The marker an interrupted `restactd restore` leaves in the data directory (ADR-0125 D3).
pub(crate) const RESTORE_MARKER: &str = "RESTORE-IN-PROGRESS.json";

/// Takes the exclusive lock on an open file. A seam so the busy and cannot-lock paths can be
/// tested without a second process.
pub(crate) trait LockProbe {
    /// `Ok(true)` acquired, `Ok(false)` held elsewhere, `Err(_)` the filesystem cannot lock.
    fn try_lock_exclusive(&self, file: &File) -> io::Result<bool>;
}

/// The real probe: a non-blocking exclusive `flock`.
pub(crate) struct FlockProbe;

impl LockProbe for FlockProbe {
    fn try_lock_exclusive(&self, file: &File) -> io::Result<bool> {
        match file.try_lock() {
            Ok(()) => Ok(true),
            Err(std::fs::TryLockError::WouldBlock) => Ok(false),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }
}

/// The held lock. Dropping it (or exiting) releases the directory.
pub(crate) struct DataDirLock {
    file: File,
    pid: u32,
}

impl DataDirLock {
    fn write_holder(&self, holder: &str) {
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let line = format!(
            "{}\n",
            serde_json::json!({
                "holder": holder,
                "pid": self.pid,
                "since": since,
                "build": crate::cli::VERSION_LINE,
            })
        );
        // Write first, then cut to length, so a reader never sees an empty file. Best effort: the
        // text only words a refusal, the flock is what holds the directory.
        if self.file.write_all_at(line.as_bytes(), 0).is_ok() {
            let _ = self.file.set_len(line.len() as u64);
        }
    }

    /// The server is listening.
    pub(crate) fn mark_serving(&self) {
        self.write_holder("server");
    }

    /// Shutdown has begun.
    pub(crate) fn mark_stopping(&self) {
        self.write_holder("stopping");
    }

    /// Clear close-on-exec so every process-isolation worker inherits the descriptor and keeps
    /// the directory locked past a crashed parent. The worker never touches it.
    pub(crate) fn inherit_across_exec(&self) {
        if let Err(e) = rustix::io::fcntl_setfd(&self.file, rustix::io::FdFlags::empty()) {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_BOOT,
                "warning: cannot let workers inherit the data directory lock: {e}"
            );
        }
    }
}

/// The result of a server's attempt on the lock.
pub(crate) enum ServerLock {
    Held(DataDirLock),
    /// The filesystem cannot lock; serve without it.
    Unlocked { warning: String },
}

/// The directory is held by another process.
#[derive(Debug)]
pub(crate) struct DirInUse {
    dir: PathBuf,
    holder: Option<(String, u64, u64)>,
}

impl std::fmt::Display for DirInUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.holder {
            Some((h, pid, since)) => {
                write!(
                    f,
                    "data directory {} is in use (restactd {h}, pid {pid}, since {since})",
                    self.dir.display()
                )
            }
            None => write!(
                f,
                "data directory {} is in use (unknown holder)",
                self.dir.display()
            ),
        }
    }
}

/// Why an offline command could not take the directory.
#[derive(Debug)]
pub(crate) enum OfflineRefusal {
    Busy(String),
    Unsupported(String),
}

impl OfflineRefusal {
    /// ADR-0125 D4: busy is 6, a filesystem that cannot lock is 3.
    #[allow(dead_code)] // used by the offline commands (restact#522)
    pub(crate) fn exit_code(&self) -> i32 {
        match self {
            OfflineRefusal::Busy(_) => 6,
            OfflineRefusal::Unsupported(_) => 3,
        }
    }
}

impl std::fmt::Display for OfflineRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OfflineRefusal::Busy(m) | OfflineRefusal::Unsupported(m) => f.write_str(m),
        }
    }
}

fn lock_path(dir: &Path) -> PathBuf {
    dir.join("locks").join("data-dir.lock")
}

/// Open (creating, never truncating) the lock file and try the lock.
fn open_and_lock(
    dir: &Path,
    probe: &dyn LockProbe,
) -> Result<Option<File>, io::Error> {
    std::fs::create_dir_all(dir.join("locks"))?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path(dir))?;
    Ok(probe.try_lock_exclusive(&file)?.then_some(file))
}

fn in_use(dir: &Path) -> DirInUse {
    let holder = std::fs::read_to_string(lock_path(dir)).ok().and_then(|t| {
        let v: serde_json::Value = serde_json::from_str(t.trim()).ok()?;
        Some((
            v.get("holder")?.as_str()?.to_string(),
            v.get("pid")?.as_u64()?,
            v.get("since")?.as_u64()?,
        ))
    });
    DirInUse {
        dir: dir.to_path_buf(),
        holder,
    }
}

/// A server's attempt at `<dir>/locks/data-dir.lock`. A busy directory is an error; a filesystem
/// that cannot lock is a warning and the server serves unlocked.
pub(crate) fn acquire_server(dir: &Path, probe: &dyn LockProbe) -> Result<ServerLock, DirInUse> {
    match open_and_lock(dir, probe) {
        Ok(Some(file)) => {
            let lock = DataDirLock {
                file,
                pid: std::process::id(),
            };
            lock.write_holder("starting");
            Ok(ServerLock::Held(lock))
        }
        Ok(None) => Err(in_use(dir)),
        Err(e) => Ok(ServerLock::Unlocked {
            warning: format!(
                "cannot lock data directory {} ({e}); serving without the one-server-per-directory lock",
                dir.display()
            ),
        }),
    }
}

/// An offline command's attempt (`checkpoint`, `restore`, `reown`). It cannot prove the
/// directory is free on a filesystem that cannot lock, so that is a refusal.
#[allow(dead_code)] // used by the offline commands (restact#522)
pub(crate) fn acquire_offline(
    dir: &Path,
    command: &str,
    probe: &dyn LockProbe,
) -> Result<DataDirLock, OfflineRefusal> {
    match open_and_lock(dir, probe) {
        Ok(Some(file)) => {
            let lock = DataDirLock {
                file,
                pid: std::process::id(),
            };
            lock.write_holder(command);
            Ok(lock)
        }
        Ok(None) => Err(OfflineRefusal::Busy(in_use(dir).to_string())),
        Err(e) => Err(OfflineRefusal::Unsupported(format!(
            "cannot lock data directory {} ({e}); the directory cannot be proven free",
            dir.display()
        ))),
    }
}

/// An interrupted restore's marker, readable or not (a directory counts). Only a successful stat
/// finds it: a directory that cannot be searched at all is not a marker, and the store's own open
/// then refuses it with the real error.
pub(crate) fn restore_marker_present(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(RESTORE_MARKER)).is_ok()
}

#[cfg(test)]
mod tests;
