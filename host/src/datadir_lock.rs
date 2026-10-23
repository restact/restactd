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
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::coordinator::LOCK_SUBDIR;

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
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(true),
                Err(std::fs::TryLockError::WouldBlock) => return Ok(false),
                Err(std::fs::TryLockError::Error(e)) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(std::fs::TryLockError::Error(e)) => return Err(e),
            }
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
        //
        // If either step fails, cut the file to nothing so a refusal reads "unknown holder"
        // rather than quoting a stale name. Untested: a failing write on an open, locked
        // descriptor needs a full disk or a fault-injecting filesystem.
        let written = self.file.write_all_at(line.as_bytes(), 0).is_ok()
            && self.file.set_len(line.len() as u64).is_ok();
        if !written {
            let _ = self.file.set_len(0);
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

/// The stable start of the warning for a filesystem that cannot lock. The integration tests in
/// `host/tests/data_dir_lock_508.rs` repeat this text (`CANNOT_LOCK_PREFIX` there); a unit test
/// here pins the two together.
pub(crate) const CANNOT_LOCK_PREFIX: &str = "cannot lock data directory";

/// The result of a server's attempt on the lock.
pub(crate) enum ServerLock {
    Held(DataDirLock),
    /// The filesystem cannot lock; serve without it.
    Unlocked { warning: String },
}

/// Why a server could not take the directory.
#[derive(Debug)]
pub(crate) enum ServerRefusal {
    /// Another process holds the lock.
    InUse(DirInUse),
    /// The `locks` directory could not be created (a file stands in its place, or the data
    /// directory is unwritable).
    LocksDir(io::Error),
    /// The lock file could not be opened (a permissions problem, a directory or a symlink in its
    /// place). The caller reports it as a failure to open the data directory.
    Open(io::Error),
}

impl std::fmt::Display for ServerRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServerRefusal::InUse(e) => e.fmt(f),
            ServerRefusal::LocksDir(e) | ServerRefusal::Open(e) => e.fmt(f),
        }
    }
}

/// Text from the lock file or a path, with control characters escaped so a refusal stays one line.
pub(crate) fn one_line(s: &str) -> String {
    s.chars()
        .flat_map(|c| {
            if c.is_control() {
                c.escape_default().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        })
        .collect()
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
                    "data directory {} is in use (restactd {}, pid {pid}, since {since})",
                    one_line(&self.dir.display().to_string()),
                    one_line(h)
                )
            }
            None => write!(
                f,
                "data directory {} is in use (unknown holder)",
                one_line(&self.dir.display().to_string())
            ),
        }
    }
}

/// Why an offline command could not take the directory.
#[derive(Debug)]
pub(crate) enum OfflineRefusal {
    /// Another process holds the directory. `holder` is what its lock text recorded, if anything
    /// (`server`, `checkpoint`, `restore`, ...); it words the message and picks a path, but the
    /// refusal itself came from the `flock`.
    Busy { message: String, holder: Option<String> },
    Unsupported(String),
}

impl OfflineRefusal {
    /// ADR-0125 D4: busy is 6, a filesystem that cannot lock is 3.
    pub(crate) fn exit_code(&self) -> i32 {
        match self {
            OfflineRefusal::Busy { .. } => 6,
            OfflineRefusal::Unsupported(_) => 3,
        }
    }
}

impl std::fmt::Display for OfflineRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OfflineRefusal::Busy { message: m, .. } | OfflineRefusal::Unsupported(m) => f.write_str(m),
        }
    }
}

fn lock_path(dir: &Path) -> PathBuf {
    locks_dir(dir).join("data-dir.lock")
}

fn locks_dir(dir: &Path) -> PathBuf {
    dir.join(LOCK_SUBDIR)
}

/// Open (creating, never truncating) the lock file. It is never followed through a symlink and
/// must be a regular file; anything else is an error here, before the lock is tried.
fn open_lock_file(dir: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(lock_path(dir))?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("the lock file is not a regular file"));
    }
    Ok(file)
}

/// The most holder text a refusal will read. A real holder line is a few hundred bytes.
const HOLDER_TEXT_CAP: u64 = 4096;

/// The holder text, read through the descriptor the lock was tried on (so a path swapped after
/// the open is never followed) and capped, so a hostile file cannot hang or flood boot. A
/// descriptor that is not a regular file reads as no holder.
fn read_holder_text(file: &File) -> Option<String> {
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut buf = Vec::new();
    // Positioned reads leave the descriptor's offset alone.
    let mut off = 0u64;
    let mut chunk = [0u8; 1024];
    while off < HOLDER_TEXT_CAP {
        let want = chunk.len().min((HOLDER_TEXT_CAP - off) as usize);
        match file.read_at(&mut chunk[..want], off) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                off += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    String::from_utf8(buf).ok()
}

fn in_use(dir: &Path, file: &File) -> DirInUse {
    let holder = read_holder_text(file).and_then(|t| {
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

/// A server's attempt at `<dir>/locks/data-dir.lock`. A busy directory or an unopenable lock file
/// is an error; only a filesystem that cannot lock is a warning, and the server serves unlocked.
pub(crate) fn acquire_server(dir: &Path, probe: &dyn LockProbe) -> Result<ServerLock, ServerRefusal> {
    std::fs::create_dir_all(locks_dir(dir)).map_err(ServerRefusal::LocksDir)?;
    let file = open_lock_file(dir).map_err(ServerRefusal::Open)?;
    match probe.try_lock_exclusive(&file) {
        Ok(true) => {
            let lock = DataDirLock {
                file,
                pid: std::process::id(),
            };
            lock.write_holder("starting");
            Ok(ServerLock::Held(lock))
        }
        Ok(false) => Err(ServerRefusal::InUse(in_use(dir, &file))),
        Err(e) => Ok(ServerLock::Unlocked {
            warning: format!(
                "{CANNOT_LOCK_PREFIX} {} ({e}); the one-server-per-directory lock is not held",
                one_line(&dir.display().to_string())
            ),
        }),
    }
}

/// An offline command's attempt (`checkpoint`, `restore`, `reown`). It cannot prove the
/// directory is free on a filesystem that cannot lock, so that is a refusal.
pub(crate) fn acquire_offline(
    dir: &Path,
    command: &str,
    probe: &dyn LockProbe,
) -> Result<DataDirLock, OfflineRefusal> {
    let cannot = |e: io::Error| {
        OfflineRefusal::Unsupported(format!(
            "cannot lock data directory {} ({e}); the directory cannot be proven free",
            one_line(&dir.display().to_string())
        ))
    };
    std::fs::create_dir_all(locks_dir(dir)).map_err(cannot)?;
    let file = open_lock_file(dir).map_err(cannot)?;
    match probe.try_lock_exclusive(&file) {
        Ok(true) => {
            let lock = DataDirLock {
                file,
                pid: std::process::id(),
            };
            lock.write_holder(command);
            Ok(lock)
        }
        Ok(false) => {
            let busy = in_use(dir, &file);
            let holder = busy.holder.as_ref().map(|(h, _, _)| h.clone());
            Err(OfflineRefusal::Busy { message: busy.to_string(), holder })
        }
        Err(e) => Err(cannot(e)),
    }
}

/// An interrupted restore's marker, readable or not (a directory counts). Only a successful stat
/// finds it: a directory that cannot be searched at all is not a marker, and the store's own open
/// then refuses it with the real error.
pub(crate) fn restore_marker_present(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(RESTORE_MARKER)).is_ok()
}

/// Open `path` read-only without following a link and without blocking on a FIFO, and accept only
/// a regular file: a link, FIFO, device or directory in a marker's place is an error, never a hang.
pub(crate) fn open_regular(path: &Path) -> io::Result<File> {
    let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32;
    let f = OpenOptions::new().read(true).custom_flags(flags).open(path)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok(f)
}

/// The snapshot an interrupted restore was restoring, from its marker, for the boot refusal to
/// name. Read through a size cap and escaped to one line; `<snapshot>` when the marker is
/// unreadable or names nothing.
pub(crate) fn interrupted_restore_source(dir: &Path) -> String {
    use std::io::Read;
    let from = open_regular(&dir.join(RESTORE_MARKER))
        .ok()
        .and_then(|f| {
            let mut buf = Vec::new();
            f.take(HOLDER_TEXT_CAP).read_to_end(&mut buf).ok()?;
            serde_json::from_slice::<serde_json::Value>(&buf).ok()
        })
        .and_then(|v| v.get("from").and_then(|f| f.as_str()).map(one_line));
    from.unwrap_or_else(|| "<snapshot>".to_string())
}

#[cfg(test)]
mod tests;
