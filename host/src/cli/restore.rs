//! `restactd restore` (restact#522, ADR-0125): replace a stopped host's store with a snapshot.
//!
//! The steps, in order, with the directory lock held throughout:
//!
//! 1. roll back an interrupted restore, if a `RESTORE-IN-PROGRESS.json` marker is found;
//! 2. copy the snapshot's artifacts into `<data-dir>/.restore-staging-<ts>/` and verify the copy
//!    (nothing live is touched until it passes);
//! 3. write the marker, move every current artifact (and `page-token.key`) into
//!    `<data-dir>/pre-restore-<ts>/`, then rename the staged artifacts into place and remove the
//!    marker.
//!
//! Everything is a rename inside the data directory, so each step is atomic and a crash leaves the
//! marker for the next run to roll back. The previous state is kept and never deleted here.

use std::path::{Path, PathBuf};

use super::checkpoint::{data_dir, fail, inside_artifacts};
use super::healthcheck::Failure;
use crate::datadir_lock::{acquire_offline, FlockProbe, OfflineRefusal, RESTORE_MARKER};
use crate::store::{copy_store_root, verify_store_root, write_atomic, FORMAT_FILE, PAGE_TOKEN_KEY_FILE, STORE_ARTIFACTS};

/// A file inside the previous-state directory, written once every artifact has been moved aside.
/// It tells a rollback whether the staged artifacts may already have been renamed into place.
const MOVED_ASIDE: &str = ".moved-aside";

pub(super) struct Args {
    pub(super) from: PathBuf,
}

pub(super) struct Done {
    pub(super) from: PathBuf,
    pub(super) previous: PathBuf,
}

fn io_fail(what: &str, e: std::io::Error) -> Failure {
    fail(1, format!("{what}: {e}"))
}

/// Remove a file, a symlink or a directory tree, whichever `path` is. A missing path is fine.
fn remove_any(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Create `<parent>/<prefix><ts>` (with a numeric suffix if taken) and return it.
fn create_unique_dir(parent: &Path, prefix: &str, ts: u64) -> std::io::Result<PathBuf> {
    for n in 0u32.. {
        let name = if n == 0 { format!("{prefix}{ts}") } else { format!("{prefix}{ts}-{n}") };
        let p = parent.join(name);
        match std::fs::create_dir(&p) {
            Ok(()) => return Ok(p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("no free directory name"))
}

/// A marker path must name a direct child of the data directory with the expected prefix, so a
/// forged marker cannot steer the rollback outside it.
fn marker_child(data: &Path, raw: Option<&str>, prefix: &str) -> Result<PathBuf, Failure> {
    let bad = || {
        fail(
            1,
            format!(
                "{} is damaged (it must name a {prefix}* directory inside {}); inspect it, move it aside and run the command again",
                data.join(RESTORE_MARKER).display(),
                data.display()
            ),
        )
    };
    let path = PathBuf::from(raw.ok_or_else(bad)?);
    let name = path.file_name().and_then(|n| n.to_str()).ok_or_else(bad)?;
    let parent = path.parent().ok_or_else(bad)?;
    let same = std::fs::canonicalize(parent).ok() == std::fs::canonicalize(data).ok();
    if !name.starts_with(prefix) || !same {
        return Err(bad());
    }
    Ok(path)
}

/// Undo an interrupted restore: move the previous artifacts back over whatever stands in their
/// place, drop artifacts that came from the staged copy, remove the staging directory and the
/// marker.
fn roll_back(data: &Path) -> Result<(), Failure> {
    let marker = data.join(RESTORE_MARKER);
    let raw = std::fs::read(&marker).map_err(|e| io_fail("cannot read the restore marker", e))?;
    let v: serde_json::Value = serde_json::from_slice(&raw).map_err(|e| {
        fail(1, format!("{} is not valid JSON ({e}); inspect it, move it aside and run the command again", marker.display()))
    })?;
    let staging = marker_child(data, v.get("staging").and_then(|s| s.as_str()), ".restore-staging-")?;
    let previous = marker_child(data, v.get("previous").and_then(|s| s.as_str()), "pre-restore-")?;
    let moved_aside = exists(&previous.join(MOVED_ASIDE));
    for name in STORE_ARTIFACTS.iter().chain([PAGE_TOKEN_KEY_FILE].iter()) {
        let kept = previous.join(name);
        let live = data.join(name);
        if exists(&kept) {
            remove_any(&live).map_err(|e| io_fail(&format!("cannot clear {}", live.display()), e))?;
            std::fs::rename(&kept, &live).map_err(|e| io_fail(&format!("cannot move {} back", kept.display()), e))?;
        } else if moved_aside && *name != PAGE_TOKEN_KEY_FILE {
            // Every original artifact was moved aside, so one standing here came from the staged
            // copy and the original had none.
            remove_any(&live).map_err(|e| io_fail(&format!("cannot clear {}", live.display()), e))?;
        }
    }
    remove_any(&staging).map_err(|e| io_fail("cannot remove the staging directory", e))?;
    let _ = std::fs::remove_file(previous.join(MOVED_ASIDE));
    let _ = std::fs::remove_dir(&previous);
    remove_any(&marker).map_err(|e| io_fail("cannot remove the restore marker", e))
}

pub(super) fn run(args: Args) -> Result<Done, Failure> {
    let dir = data_dir("restore into")?;
    let data = std::fs::canonicalize(&dir).map_err(|e| fail(2, format!("RESTACT_DATA_DIR {}: {e}", dir.display())))?;
    let from = match std::fs::canonicalize(&args.from) {
        Ok(p) => p,
        Err(e) => return Err(fail(2, format!("--from {} cannot be used: {e}", args.from.display()))),
    };
    if !from.is_dir() {
        return Err(fail(2, format!("--from {} is not a directory", args.from.display())));
    }
    if from == data {
        return Err(fail(2, format!("--from {} is the data directory itself", args.from.display())));
    }
    if inside_artifacts(&from, &data) {
        return Err(fail(2, format!("--from {} lies inside the store artifacts of {}", args.from.display(), data.display())));
    }
    if !from.join(FORMAT_FILE).is_file() {
        // A diagnostic in-memory dump, or not a store at all: say which, touch nothing.
        return Err(fail(1, verify_store_root(&from).err().unwrap_or_else(|| "not a store root".into())));
    }
    let lock = match acquire_offline(&dir, "restore", &FlockProbe) {
        Ok(l) => l,
        Err(e @ OfflineRefusal::Busy { .. }) => return Err(fail(6, e.to_string())),
        Err(e) => return Err(fail(e.exit_code() as u8, e.to_string())),
    };
    let result = restore_locked(&dir, &args.from, &from);
    drop(lock);
    result
}

fn restore_locked(dir: &Path, shown_from: &Path, from: &Path) -> Result<Done, Failure> {
    if crate::datadir_lock::restore_marker_present(dir) {
        roll_back(dir)?;
    }
    let ts = crate::store::now_unix();
    let staging =
        create_unique_dir(dir, ".restore-staging-", ts).map_err(|e| io_fail("cannot create the staging directory", e))?;
    let abandon = |msg: String| {
        let _ = remove_any(&staging);
        fail(1, msg)
    };
    copy_store_root(from, &staging).map_err(|e| abandon(format!("copying the snapshot failed: {e}")))?;
    verify_store_root(&staging).map_err(|e| abandon(format!("the snapshot failed verification: {e}")))?;

    let previous = create_unique_dir(dir, "pre-restore-", ts).map_err(|e| abandon(format!("cannot create the pre-restore directory: {e}")))?;
    let marker = dir.join(RESTORE_MARKER);
    let body = serde_json::json!({ "from": from, "staging": staging, "previous": previous }).to_string();
    if let Err(e) = write_atomic(&marker, body.as_bytes()) {
        let _ = std::fs::remove_dir(&previous);
        return Err(abandon(format!("cannot write the restore marker: {e}")));
    }
    // From here a failure leaves the marker, so the next run rolls back; try to do that now.
    let swap = || -> Result<(), String> {
        for name in STORE_ARTIFACTS.iter().chain([PAGE_TOKEN_KEY_FILE].iter()) {
            let live = dir.join(name);
            if exists(&live) {
                std::fs::rename(&live, previous.join(name)).map_err(|e| format!("cannot move {} aside: {e}", live.display()))?;
            }
        }
        std::fs::write(previous.join(MOVED_ASIDE), b"").map_err(|e| format!("cannot record the move-aside: {e}"))?;
        for name in STORE_ARTIFACTS {
            let staged = staging.join(name);
            if exists(&staged) {
                std::fs::rename(&staged, dir.join(name)).map_err(|e| format!("cannot move {} into place: {e}", staged.display()))?;
            }
        }
        Ok(())
    };
    if let Err(msg) = swap() {
        return Err(match roll_back(dir) {
            Ok(()) => fail(1, format!("{msg}; the previous state was put back")),
            Err(f) => fail(
                1,
                format!("{msg}; rolling back failed ({}); run `restactd restore --from {}` to finish", f.msg, shown_from.display()),
            ),
        });
    }
    let _ = std::fs::remove_file(previous.join(MOVED_ASIDE));
    remove_any(&marker).map_err(|e| io_fail("cannot remove the restore marker", e))?;
    let _ = std::fs::remove_dir_all(&staging);
    Ok(Done { from: shown_from.to_path_buf(), previous })
}
