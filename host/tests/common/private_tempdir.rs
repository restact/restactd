//! A 0700 temp directory whatever the ambient umask (restact#500).
//!
//! The host refuses a secrets or data directory that is group- or world-accessible, and a bare
//! `tempfile::tempdir()` creates its directory at 0777 & !umask, so it is 0775 under umask 002.
//! This helper forces 0700 whatever the ambient umask. Integration tests include it once at the
//! crate root with `#[path = "common/private_tempdir.rs"] mod private_tempdir;`; support modules
//! reach it as `crate::private_tempdir`.

#![allow(dead_code)]

use std::os::unix::fs::PermissionsExt;

/// A fresh temp directory restricted to its owner (0700).
pub fn private_tempdir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    dir
}

/// Like [`private_tempdir`], but on tmpfs (`/dev/shm`) when it is writable, so a test that issues
/// hundreds of durable writes does not queue behind the disk's fsync latency (restact#1669).
pub fn private_tempdir_fast() -> tempfile::TempDir {
    let shm = std::path::Path::new("/dev/shm");
    if cfg!(target_os = "linux") && shm.is_dir() {
        if let Ok(dir) = tempfile::Builder::new().prefix("restactd-test-").tempdir_in(shm) {
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).expect("chmod 0700");
            return dir;
        }
    }
    private_tempdir()
}
