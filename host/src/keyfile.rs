//! A 32-byte secret in a file beside the data, created race-free and read back through strict
//! checks (ADR-0119 D3, reused by the page-token key, ADR-0071 A4).
//!
//! The caller supplies the fresh random bytes, so this module draws nothing itself. A key is
//! written 0600 to a `create_new` temporary file and hard-linked into place, so concurrent
//! processes agree on whichever link lands first. It is read with `O_NOFOLLOW|O_NONBLOCK` and
//! checked on the open handle: a regular file, owned by the server's user, no group or other bits,
//! exactly 32 bytes.

use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use rustix::fs::OFlags;
use zeroize::Zeroizing;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn euid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// Read `<dir>/<name>` if present, else create it from `fresh` through a temporary file
/// hard-linked into place. Returns the file's bytes, which equal `fresh` only when this call's
/// link won.
pub(crate) fn get_or_create(dir: &Path, name: &str, fresh: &[u8; 32]) -> Result<Zeroizing<[u8; 32]>, String> {
    let path = dir.join(name);
    for _ in 0..3 {
        match std::fs::symlink_metadata(&path) {
            Ok(_) => return read_checked(&path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
        let tmp = dir.join(format!(".{name}.{}.{}.tmp", std::process::id(), TMP_SEQ.fetch_add(1, Ordering::Relaxed)));
        let written = (|| -> std::io::Result<()> {
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
            f.write_all(fresh)?;
            f.sync_all()
        })();
        let linked = written.and_then(|()| std::fs::hard_link(&tmp, &path));
        let _ = std::fs::remove_file(&tmp);
        match linked {
            // Won: read it back through the same checks the loser applies.
            Ok(()) => return read_checked(&path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("cannot create the key: {e}")),
        }
    }
    Err("cannot create the key".to_string())
}

/// Write `<dir>/<name>` from `key` whatever is there: a 0600 temporary file renamed over it, so a reader
/// sees the old key or the new, never a partial one. Returns the key as read back through the checks.
pub(crate) fn replace(dir: &Path, name: &str, key: &[u8; 32]) -> Result<Zeroizing<[u8; 32]>, String> {
    let path = dir.join(name);
    let tmp = dir.join(format!(".{name}.{}.{}.tmp", std::process::id(), TMP_SEQ.fetch_add(1, Ordering::Relaxed)));
    let written = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(key)?;
        f.sync_all()?;
        std::fs::rename(&tmp, &path)?;
        crate::store::sync_dir(dir)
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot replace the key: {e}"));
    }
    read_checked(&path)
}

/// Read `<dir>/<name>` if it is there. Absent is `Ok(None)`; nothing is ever created.
pub(crate) fn read_if_present(dir: &Path, name: &str) -> Result<Option<Zeroizing<[u8; 32]>>, String> {
    let path = dir.join(name);
    match std::fs::symlink_metadata(&path) {
        Ok(_) => read_checked(&path).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// Open and check a key file, then read its 32 bytes.
pub(crate) fn read_checked(path: &Path) -> Result<Zeroizing<[u8; 32]>, String> {
    // One open decides everything: no link followed, no blocking on a FIFO, then fstat the handle.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)
        .map_err(|e| e.to_string())?;
    let md = file.metadata().map_err(|e| e.to_string())?;
    if !md.is_file() || md.uid() != euid() {
        return Err("not a regular file owned by the server's user".to_string());
    }
    if md.mode() & 0o177 != 0 {
        return Err(format!("mode {:o} is looser than 0600", md.mode() & 0o777));
    }
    if md.len() != 32 {
        return Err(format!("{} bytes; the key is exactly 32", md.len()));
    }
    let mut buf = Zeroizing::new(Vec::with_capacity(32));
    file.take(33).read_to_end(&mut buf).map_err(|e| e.to_string())?;
    let mut out = Zeroizing::new([0u8; 32]);
    if buf.len() != 32 {
        return Err(format!("{} bytes; the key is exactly 32", buf.len()));
    }
    out.copy_from_slice(&buf);
    Ok(out)
}
