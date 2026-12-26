//! The list in a data directory (ADR-0225 D2): replaced in one step, and changed under a lock of its own, so that
//! it works beside a live server.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::{Full, List, LIST_FILE};
use crate::datadir_lock::{one_line, LockProbe};

const LOCK_FILE: &str = "refused-subjects.lock";

/// How long to wait for another holder of the list before giving up.
pub(crate) const LOCK_WAIT: Duration = Duration::from_secs(10);

const LOCK_POLL: Duration = Duration::from_millis(50);

pub(crate) fn path(data_dir: &Path) -> PathBuf {
    data_dir.join(LIST_FILE)
}

fn shown(path: &Path) -> String {
    one_line(&path.display().to_string())
}

/// The file's bytes; `None` when there is no file. The error names the file.
pub(crate) fn read_bytes(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let cannot = |e: io::Error| format!("cannot read {}: {e}", shown(path));
    let mut file = match crate::datadir_lock::open_regular(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(cannot(e)),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(cannot)?;
    Ok(Some(bytes))
}

pub(crate) fn parse(path: &Path, bytes: &[u8]) -> Result<List, String> {
    List::parse(bytes).map_err(|e| format!("{} is not a list of refused subjects: {e}", shown(path)))
}

/// The list at `path`; `None` when there is no file.
pub(crate) fn read(path: &Path) -> Result<Option<List>, String> {
    read_bytes(path)?.map(|bytes| parse(path, &bytes)).transpose()
}

#[derive(Debug)]
pub(crate) enum LockError {
    /// Another holder kept the list for the whole wait.
    Busy,
    Failed(String),
}

/// The held lock of the list. Closing the file, on drop, unlocks it.
pub(crate) struct ListLock {
    _file: File,
    /// Why the filesystem cannot lock, when it cannot: the holder then holds nothing.
    pub(crate) no_locks: Option<io::Error>,
}

pub(crate) fn lock(data_dir: &Path, probe: &dyn LockProbe, wait: Duration) -> Result<ListLock, LockError> {
    let dir = data_dir.join(crate::coordinator::LOCK_SUBDIR);
    let at = dir.join(LOCK_FILE);
    let cannot = |e: io::Error| LockError::Failed(format!("cannot open {}: {e}", shown(&at)));
    std::fs::create_dir_all(&dir).map_err(cannot)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&at)
        .map_err(cannot)?;
    let end = Instant::now() + wait;
    loop {
        match probe.try_lock_exclusive(&file) {
            Ok(true) => return Ok(ListLock { _file: file, no_locks: None }),
            Ok(false) if Instant::now() >= end => return Err(LockError::Busy),
            Ok(false) => std::thread::sleep(LOCK_POLL),
            Err(e) => return Ok(ListLock { _file: file, no_locks: Some(e) }),
        }
    }
}

#[derive(Debug)]
pub(crate) enum ChangeError {
    Busy,
    Full,
    Failed(String),
}

/// Apply `edit` under the lock and replace the file; `edit` returns whether there is anything to write. Where the
/// filesystem cannot lock, `warn` is told and `took` checks the file read back, since another writer can have
/// replaced it. Returns what `edit` returned.
pub(crate) fn change(
    data_dir: &Path,
    probe: &dyn LockProbe,
    wait: Duration,
    warn: &dyn Fn(&str),
    edit: impl FnOnce(&mut List) -> Result<bool, Full>,
    took: impl Fn(&List) -> bool,
) -> Result<bool, ChangeError> {
    let held = lock(data_dir, probe, wait).map_err(|e| match e {
        LockError::Busy => ChangeError::Busy,
        LockError::Failed(m) => ChangeError::Failed(m),
    })?;
    if let Some(e) = &held.no_locks {
        warn(&format!("this filesystem cannot lock ({e}); do not run two of these commands at once"));
    }
    let path = path(data_dir);
    let found = read(&path).map_err(ChangeError::Failed)?;
    let is_new = found.is_none();
    let mut list = found.unwrap_or_default();
    if !edit(&mut list).map_err(|Full| ChangeError::Full)? {
        return Ok(false);
    }
    // A server keeps refusing by a file that vanished, until this one takes its place.
    if is_new {
        warn(&format!("there was no {}, so this starts a new list", shown(&path)));
    }
    let cannot = |e: io::Error| ChangeError::Failed(format!("cannot write {}: {e}", shown(&path)));
    let bytes = list.to_bytes().map_err(|e| cannot(io::Error::other(e)))?;
    crate::store::write_atomic(&path, &bytes).map_err(cannot)?;
    if held.no_locks.is_some() && !read(&path).map_err(ChangeError::Failed)?.is_some_and(|l| took(&l)) {
        return Err(ChangeError::Failed(format!(
            "the change is not in {}: something else wrote it at the same time; run the command again",
            shown(&path)
        )));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::datadir_lock::FlockProbe;

    struct NoLocks;
    impl LockProbe for NoLocks {
        fn try_lock_exclusive(&self, _: &File) -> io::Result<bool> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
    }

    struct Held;
    impl LockProbe for Held {
        fn try_lock_exclusive(&self, _: &File) -> io::Result<bool> {
            Ok(false)
        }
    }

    fn refuse(list: &mut List) -> Result<bool, Full> {
        list.refuse("sam", None, 1).map(|()| true)
    }

    fn has_sam(list: &List) -> bool {
        list.get("sam").is_some()
    }

    #[test]
    fn a_filesystem_that_cannot_lock_is_said_and_the_change_is_made() {
        let dir = tempfile::tempdir().unwrap();
        let said = RefCell::new(Vec::new());
        let warn = |m: &str| said.borrow_mut().push(m.to_string());
        assert!(change(dir.path(), &NoLocks, Duration::ZERO, &warn, refuse, has_sam).unwrap());
        assert!(said.borrow().iter().any(|m| m.contains("cannot lock")), "it says so: {said:?}");
        assert!(has_sam(&read(&path(dir.path())).unwrap().unwrap()));
    }

    #[test]
    fn a_new_list_is_said_once() {
        let dir = tempfile::tempdir().unwrap();
        let said = RefCell::new(Vec::new());
        let warn = |m: &str| said.borrow_mut().push(m.to_string());
        let wait = Duration::ZERO;
        assert!(!change(dir.path(), &FlockProbe, wait, &warn, |l| Ok(l.allow("sam")), |_| true).unwrap());
        assert!(said.borrow().is_empty(), "nothing is written: {said:?}");
        assert!(change(dir.path(), &FlockProbe, wait, &warn, refuse, has_sam).unwrap());
        assert!(change(dir.path(), &FlockProbe, wait, &warn, refuse, has_sam).unwrap());
        assert_eq!(said.borrow().len(), 1, "{said:?}");
        assert!(said.borrow()[0].contains(LIST_FILE), "{said:?}");
    }

    #[test]
    fn without_locks_a_change_that_is_not_read_back_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let got = change(dir.path(), &NoLocks, Duration::ZERO, &|_| {}, refuse, |_| false);
        assert!(matches!(got, Err(ChangeError::Failed(_))), "{got:?}");
    }

    #[test]
    fn a_held_list_is_busy_and_stays_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let got = change(dir.path(), &Held, Duration::ZERO, &|_| {}, refuse, has_sam);
        assert!(matches!(got, Err(ChangeError::Busy)), "{got:?}");
        assert_eq!(read(&path(dir.path())), Ok(None));
    }

    #[test]
    fn a_directory_in_the_lists_place_is_an_error_that_names_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(path(dir.path())).unwrap();
        assert!(read(&path(dir.path())).unwrap_err().contains(LIST_FILE));
    }
}
