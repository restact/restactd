//! `restactd restore` (restact#522, ADR-0125 D3): replace a stopped host's store with a snapshot.
//!
//! The steps, in order, with the directory lock held from step 3:
//!
//! 1. `--from` must be a snapshot outside the data directory's `store/`;
//! 2. the data directory is created if missing, and must be a store root, hold a restore marker or
//!    hold nothing but the entries a data directory may carry;
//! 3. the lock;
//! 4. an interrupted restore (a `RESTORE-IN-PROGRESS.json` marker) is rolled back, and a staging
//!    directory no marker names is removed;
//! 5. the snapshot's artifacts are copied into `<data-dir>/.restore-staging-<ts>/` and verified;
//! 6. the marker is written, every current artifact is renamed into `<data-dir>/pre-restore-<ts>/`
//!    (phase A) and every staged artifact is renamed into place, `store/format.json` first (phase B);
//!    removing the marker is the commit point.
//!
//! A snapshot, the staging directory and `pre-restore-<ts>/` all mirror the data directory: the store
//! artifacts under `store/` and the parent-only `webhook-replay.log` at the root. An artifact is named
//! by its path under the data directory (`store/blobs`, `webhook-replay.log`). `store/page-token.key`
//! moves aside in phase A but is never staged, so the next boot makes a new one. `identity.key`, beside
//! `store/`, is never staged, copied or moved aside: the live key stays in place. `refused-subjects.json`, at the
//! root too, is never replaced: the snapshot's goes in only where there is none, and a rollback leaves it
//! (ADR-0225 D7).
//!
//! Every step is a rename that first checks where its artifact is, so a run cut off anywhere is
//! finished or undone by the next run from the same marker. The marker holds only `ts` and `from`:
//! the directories are derived from `ts` here and never read from the marker.

use std::path::{Path, PathBuf};

use super::checkpoint::{data_dir, fail, is_store_root};
use super::healthcheck::Failure;
use crate::datadir_lock::{acquire_offline, one_line, restore_marker_present, FlockProbe, RESTORE_MARKER};
use crate::refused_subjects::{file, LIST_FILE};
use crate::store::{
    copy_of_snapshot, fs_store_root, old_layout_refusal, sync_dir, sync_tree, under_store_root, verify_snapshot,
    verify_store_root, write_atomic, FORMAT_FILE, PAGE_TOKEN_KEY_FILE, STORE_ARTIFACTS, STORE_SUBDIR,
    WEBHOOK_REPLAY_LOG,
};

const STAGING_PREFIX: &str = ".restore-staging-";
const PRE_PREFIX: &str = "pre-restore-";

/// The data-directory path of a store artifact.
fn in_store(name: &str) -> String {
    format!("{STORE_SUBDIR}/{name}")
}

/// Everything a restore replaces, by path under the data directory: the store's artifacts and the
/// replay log beside it.
fn replaced() -> Vec<String> {
    STORE_ARTIFACTS.iter().map(|n| in_store(n)).chain([WEBHOOK_REPLAY_LOG.to_string()]).collect()
}

/// What phase A moves aside: what a restore replaces, and the page-token key.
fn moved_aside() -> Vec<String> {
    replaced().into_iter().chain([in_store(PAGE_TOKEN_KEY_FILE)]).collect()
}

/// Phase B installs `store/format.json` first, then the rest; the rollback undoes them in reverse, so
/// `store/format.json` goes back to staging last.
fn install_order() -> Vec<String> {
    let format = in_store(FORMAT_FILE);
    std::iter::once(format.clone()).chain(replaced().into_iter().filter(|n| *n != format)).collect()
}

/// The one place a step touches the file system's names: production passes `std::fs::rename`, the
/// unit tests pass a recording or failing stand-in.
type Rename<'a> = &'a mut dyn FnMut(&Path, &Path) -> std::io::Result<()>;

/// Entries a data directory without a store may hold (D3 step 2), among them the identity key an operator places
/// before a restore. `store/` itself may hold only [`ALLOWED_IN_STORE`].
const ALLOWED_BESIDES: [&str; 5] = ["lost+found", "locks", "snapshots", crate::store::IDENTITY_KEY_FILE, LIST_FILE];

/// What a `store/` without a format stamp may hold: the lock files and the page-token key a server creates
/// before the store has anything to stamp.
const ALLOWED_IN_STORE: [&str; 2] = ["locks", PAGE_TOKEN_KEY_FILE];

/// The most marker text the command reads.
const MARKER_CAP: u64 = 64 * 1024;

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

/// Whether anything stands at `path`, without following a link.
fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// A real directory (not a link to one).
fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).map(|m| m.is_dir()).unwrap_or(false)
}

/// Remove a file, a link or a directory tree, whichever `path` is, without following a link. A
/// missing path is fine.
fn remove_any(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Rename `from` to `to`, which must not exist; the directory `to` goes into is created if missing.
fn move_to(from: &Path, to: &Path, rename: Rename) -> Result<(), String> {
    if exists(to) {
        return Err(format!(
            "{} is in the way of {}",
            one_line(&to.display().to_string()),
            one_line(&from.display().to_string())
        ));
    }
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", one_line(&parent.display().to_string())))?;
    }
    rename(from, to).map_err(|e| {
        format!("cannot move {} to {}: {e}", one_line(&from.display().to_string()), one_line(&to.display().to_string()))
    })
}

/// `<digits>` or `<digits>-<digits>`: the only `ts` this command writes.
fn valid_ts(ts: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit());
    match ts.split_once('-') {
        None => digits(ts),
        Some((a, b)) => digits(a) && digits(b),
    }
}

/// What an interrupted restore's marker says.
struct Marker {
    ts: String,
}

impl Marker {
    fn staging(&self, data: &Path) -> PathBuf {
        data.join(format!("{STAGING_PREFIX}{}", self.ts))
    }
    fn previous(&self, data: &Path) -> PathBuf {
        data.join(format!("{PRE_PREFIX}{}", self.ts))
    }
}

fn marker_body(ts: &str, from: &Path) -> String {
    serde_json::json!({ "ts": ts, "from": from.display().to_string() }).to_string()
}

/// Read the marker through a size cap, without following a link; its `ts` must be in this
/// command's format. Anything else is unreadable (exit 1, nothing touched).
fn read_marker(data: &Path) -> Result<Marker, Failure> {
    use std::io::Read;
    let path = data.join(RESTORE_MARKER);
    let unreadable = |why: String| {
        fail(
            1,
            format!(
                "{} is unreadable ({why}); inspect it, move it aside and run the command again",
                one_line(&path.display().to_string())
            ),
        )
    };
    let f = crate::datadir_lock::open_regular(&path).map_err(|e| unreadable(e.to_string()))?;
    let mut buf = Vec::new();
    f.take(MARKER_CAP).read_to_end(&mut buf).map_err(|e| unreadable(e.to_string()))?;
    let v: serde_json::Value = serde_json::from_slice(&buf).map_err(|e| unreadable(format!("not valid JSON: {e}")))?;
    let ts = v
        .get("ts")
        .and_then(|t| t.as_str())
        .filter(|t| valid_ts(t))
        .ok_or_else(|| unreadable("no usable ts".into()))?;
    Ok(Marker { ts: ts.to_string() })
}

/// Undo an interrupted restore. Staging tells which side of phase B the run reached: a verified
/// staged copy always holds `format.json`, phase B moves it out first and this moves it back last,
/// so staging holds it exactly when no live artifact came from staging. Nothing is deleted until
/// every original is back.
fn roll_back(data: &Path, marker: &Marker, rename: Rename) -> Result<(), String> {
    let staging = marker.staging(data);
    let previous = marker.previous(data);
    let staged_has_format =
        std::fs::symlink_metadata(staging.join(in_store(FORMAT_FILE))).map(|m| m.is_file()).unwrap_or(false);
    if !staged_has_format {
        // Every live artifact came from staging: send each back, `format.json` last.
        for name in install_order().iter().rev() {
            let live = data.join(name);
            if exists(&live) {
                move_to(&live, &staging.join(name), rename)?;
            }
        }
    }
    if is_real_dir(&previous) {
        for name in &moved_aside() {
            let kept = previous.join(name);
            if exists(&kept) {
                move_to(&kept, &data.join(name), rename)?;
            }
        }
    }
    // The renames moved entries in and out of `store/` and `previous/store/` too; `is_dir` follows a linked `store/`.
    for dir in [fs_store_root(data), previous.join(STORE_SUBDIR)] {
        if dir.is_dir() {
            sync_dir(&dir).map_err(|e| format!("cannot flush {}: {e}", one_line(&dir.display().to_string())))?;
        }
    }
    sync_dir(data).map_err(|e| format!("cannot flush the data directory: {e}"))?;
    remove_any(&data.join(RESTORE_MARKER)).map_err(|e| format!("cannot remove the restore marker: {e}"))?;
    sync_dir(data).map_err(|e| format!("cannot flush the data directory: {e}"))?;
    remove_any(&staging).map_err(|e| format!("cannot remove the staging directory: {e}"))?;
    // Empty now; a pre-restore directory that holds anything else is left for the operator.
    let _ = std::fs::remove_dir(previous.join(STORE_SUBDIR));
    let _ = std::fs::remove_dir(&previous);
    Ok(())
}

/// Step 4: finish off whatever an earlier run left behind.
fn recover(data: &Path, rename: Rename) -> Result<(), Failure> {
    if restore_marker_present(data) {
        let marker = read_marker(data)?;
        let (staging, previous) = (marker.staging(data), marker.previous(data));
        if !is_real_dir(&staging) {
            return Err(fail(
                1,
                format!(
                    "{} names a staging directory ({}) that is not there as a directory; inspect it, move it aside and run the command again",
                    one_line(&data.join(RESTORE_MARKER).display().to_string()),
                    one_line(&staging.display().to_string())
                ),
            ));
        }
        if exists(&previous) && !is_real_dir(&previous) {
            return Err(fail(
                1,
                format!(
                    "{} is not a directory; inspect it and run the command again",
                    one_line(&previous.display().to_string())
                ),
            ));
        }
        roll_back(data, &marker, rename).map_err(|e| {
            fail(1, format!("rolling back the interrupted restore failed ({e}); run the command again"))
        })?;
    }
    // A staging directory no marker names is a copy that never reached its marker.
    if let Ok(entries) = std::fs::read_dir(data) {
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with(STAGING_PREFIX) {
                remove_any(&e.path()).map_err(|e| io_fail("cannot remove a leftover staging directory", e))?;
            }
        }
    }
    Ok(())
}

/// Step 2 on an existing directory: a store root, one holding a marker, or one holding only what a
/// data directory may carry.
fn check_data_dir_contents(dir: &Path) -> Result<(), Failure> {
    if let Some(msg) = old_layout_refusal(dir) {
        return Err(fail(2, msg));
    }
    if is_store_root(&fs_store_root(dir)) || restore_marker_present(dir) {
        return Ok(());
    }
    let entries = std::fs::read_dir(dir)
        .map_err(|e| fail(2, format!("RESTACT_DATA_DIR {}: {e}", one_line(&dir.display().to_string()))))?;
    for e in entries {
        let e = e.map_err(|e| fail(2, format!("RESTACT_DATA_DIR {}: {e}", one_line(&dir.display().to_string()))))?;
        let name = e.file_name().to_string_lossy().into_owned();
        let ok = ALLOWED_BESIDES.contains(&name.as_str())
            || name.starts_with(PRE_PREFIX)
            || name.starts_with(STAGING_PREFIX)
            || (name == STORE_SUBDIR && only_allowed_in_store(&e.path()));
        if !ok {
            return Err(fail(
                2,
                format!(
                    "RESTACT_DATA_DIR {} is neither a store nor empty (it holds {}); refusing to restore into it",
                    one_line(&dir.display().to_string()),
                    one_line(&name)
                ),
            ));
        }
    }
    Ok(())
}

/// Whether the directory `store` is a real directory holding nothing but [`ALLOWED_IN_STORE`].
fn only_allowed_in_store(store: &Path) -> bool {
    is_real_dir(store)
        && std::fs::read_dir(store)
            .map(|d| d.flatten().all(|e| ALLOWED_IN_STORE.contains(&e.file_name().to_string_lossy().as_ref())))
            .unwrap_or(false)
}

pub(super) fn run(args: Args) -> Result<Done, Failure> {
    let dir = data_dir("restore into", true)?;
    let shown = |p: &Path| one_line(&p.display().to_string());
    let from = match std::fs::canonicalize(&args.from) {
        Ok(p) => p,
        Err(e) => return Err(fail(2, format!("--from {} cannot be used: {e}", shown(&args.from)))),
    };
    if !from.is_dir() {
        return Err(fail(2, format!("--from {} is not a directory", shown(&args.from))));
    }
    let data = std::fs::canonicalize(&dir).ok();
    if let Some(data) = &data {
        if from == *data {
            return Err(fail(2, format!("--from {} is the data directory itself", shown(&args.from))));
        }
        if under_store_root(&from, data) {
            return Err(fail(
                2,
                format!("--from {} lies inside the store directory of {}", shown(&args.from), shown(data)),
            ));
        }
    }
    // The snapshot's `store/` must be a real directory, as `checkpoint`'s verification demands, not a link.
    if !is_real_dir(&from.join(STORE_SUBDIR)) || !from.join(STORE_SUBDIR).join(FORMAT_FILE).is_file() {
        // A diagnostic in-memory dump, a snapshot of the old layout, or not a snapshot at all: say which, touch nothing.
        return Err(fail(
            1,
            verify_snapshot(&from).err().unwrap_or_else(|| format!("{} is not a snapshot", shown(&from))),
        ));
    }
    if data.is_some() {
        check_data_dir_contents(&dir)?;
    } else {
        // D3.2: a missing data directory is created, so a restore onto a fresh volume works.
        std::fs::create_dir_all(&dir)
            .map_err(|e| fail(2, format!("cannot create RESTACT_DATA_DIR {}: {e}", shown(&dir))))?;
    }
    let lock = match acquire_offline(&dir, "restore", &FlockProbe) {
        Ok(l) => l,
        Err(e) => return Err(fail(e.exit_code() as u8, e.to_string())),
    };
    let result = restore_locked(&dir, &args.from, &from);
    drop(lock);
    result
}

/// A `ts` for which neither derived directory exists: the unix time, with a counter when two
/// restores share a second.
fn pick_ts(data: &Path) -> String {
    let now = crate::store::now_unix();
    for n in 0u32.. {
        let ts = if n == 0 { now.to_string() } else { format!("{now}-{n}") };
        let m = Marker { ts: ts.clone() };
        if !exists(&m.staging(data)) && !exists(&m.previous(data)) {
            return ts;
        }
    }
    now.to_string()
}

/// Phase A (every current artifact and the page-token key into `previous`), then phase B (every
/// staged artifact into place, `store/format.json` first).
fn swap(data: &Path, staging: &Path, previous: &Path, rename: Rename) -> Result<(), String> {
    std::fs::create_dir(previous)
        .map_err(|e| format!("cannot create {}: {e}", one_line(&previous.display().to_string())))?;
    for name in &moved_aside() {
        let live = data.join(name);
        if exists(&live) {
            move_to(&live, &previous.join(name), rename)?;
        }
    }
    // Moves out are durable before any move in, `store/` entries included (ADR-0125 D3).
    let (live_store, kept_store) = (fs_store_root(data), previous.join(STORE_SUBDIR));
    // Either may be absent (a restore onto a fresh volume moves nothing aside).
    for dir in [&live_store, &kept_store] {
        if dir.is_dir() {
            flush(dir)?;
        }
    }
    flush(data)?;
    flush(previous)?;
    for name in &install_order() {
        let staged = staging.join(name);
        if exists(&staged) {
            move_to(&staged, &data.join(name), rename)?;
        }
    }
    flush(&live_store)?;
    flush(&staging.join(STORE_SUBDIR))?;
    flush(data)
}

/// Put the staged list in where the directory has none, so no restore replaces one.
fn install_list(data: &Path, staging: &Path, rename: Rename) -> Result<(), String> {
    let (staged, live) = (staging.join(LIST_FILE), data.join(LIST_FILE));
    if !exists(&staged) || exists(&live) {
        return Ok(());
    }
    move_to(&staged, &live, rename)?;
    flush(data)
}

/// Flush a directory's entries, naming it on failure.
fn flush(dir: &Path) -> Result<(), String> {
    sync_dir(dir).map_err(|e| format!("cannot flush {}: {e}", one_line(&dir.display().to_string())))
}

fn restore_locked(dir: &Path, shown_from: &Path, from: &Path) -> Result<Done, Failure> {
    recover(dir, &mut |a, b| std::fs::rename(a, b))?;
    // Step 5: the staging directory is created create-new; a lost race picks the next counter.
    let (marker, staging) = loop {
        let m = Marker { ts: pick_ts(dir) };
        let st = m.staging(dir);
        match std::fs::create_dir(&st) {
            Ok(()) => break (m, st),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(io_fail("cannot create the staging directory", e)),
        }
    };
    let abandon = |msg: String| {
        let _ = remove_any(&staging);
        fail(1, msg)
    };
    copy_of_snapshot(from, &staging).map_err(|e| abandon(format!("copying the snapshot failed: {e}")))?;
    // Step 6.
    verify_store_root(&staging.join(STORE_SUBDIR))
        .map_err(|e| abandon(format!("the snapshot failed verification: {e}")))?;
    let listed = file::read(&staging.join(LIST_FILE))
        .map_err(|e| abandon(format!("the snapshot failed verification: {e}")))?
        .is_some();
    sync_tree(&staging).map_err(|e| abandon(format!("cannot flush the staged copy: {e}")))?;
    // A `restactd subject` that began before the marker must not write between the check and the rename below.
    let _list_lock = if listed {
        Some(file::lock(dir, &FlockProbe, file::LOCK_WAIT).map_err(|e| {
            let _ = remove_any(&staging);
            match e {
                file::LockError::Busy => fail(6, "another `restactd subject` command kept the list; try again"),
                file::LockError::Failed(m) => fail(1, m),
            }
        })?)
    } else {
        None
    };

    // Step 7: the marker, then phase A, then phase B.
    let marker_path = dir.join(RESTORE_MARKER);
    write_atomic(&marker_path, marker_body(&marker.ts, from).as_bytes()).and_then(|()| sync_dir(dir)).map_err(|e| {
        let _ = remove_any(&marker_path);
        abandon(format!("cannot write the restore marker: {e}"))
    })?;
    let previous = marker.previous(dir);
    let mut real = |a: &Path, b: &Path| std::fs::rename(a, b);
    let swapped = swap(dir, &staging, &previous, &mut real);
    if let Err(msg) = swapped.and_then(|()| install_list(dir, &staging, &mut real)) {
        return Err(match roll_back(dir, &marker, &mut real) {
            Ok(()) => fail(1, format!("{msg}; the previous state was put back")),
            Err(why) => fail(
                1,
                format!(
                    "{msg}; rolling back failed ({why}); run `restactd restore --from {}` to finish",
                    one_line(&shown_from.display().to_string())
                ),
            ),
        });
    }
    // The commit point is the marker's removal; the staging directory is empty by now.
    remove_any(&marker_path).map_err(|e| io_fail("cannot remove the restore marker", e))?;
    let _ = sync_dir(dir);
    let _ = remove_any(&staging);
    Ok(Done { from: shown_from.to_path_buf(), previous })
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod webhook_replay_tests;
#[cfg(test)]
mod wipe_leftover_tests;
