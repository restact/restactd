//! ADR-0164 D4: one isolation host's slice of the compile-cache root. Hosts on one machine often share a root, so
//! each boot makes a random instance id and its own `slots/<id>/` and `refused/<id>/` directories; its pool and
//! its remembered refusals are then its own. The directory is kept alive by an exclusive lock on `alive`, which
//! the kernel drops when the owner exits, and a later boot sweeps only what is dead.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rustix::fs::{flock, FlockOperation};

/// An `alive` file younger than this is never swept: its owner may have opened it and not yet locked it.
const SWEEP_AGE: Duration = Duration::from_secs(60);

/// An instance id: 128 random bits, 32 lowercase hex digits, so no caller text ever reaches a path.
pub(crate) fn is_instance_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The directories of one live isolation parent.
pub(crate) struct Instance {
    id: String,
    slots: PathBuf,
    /// Held for the host's whole life; the lock is what says the instance is alive.
    _alive: File,
}

fn mkdir(p: &Path) -> io::Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(p) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}

impl Instance {
    /// Sweep dead instances under `root`, then make and lock this host's own. A root that cannot hold them refuses
    /// boot with what to do about it (ADR-0164 D4).
    pub(crate) fn create(root: &Path) -> io::Result<Instance> {
        Self::make(root).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!(
                    "the compile cache {} cannot hold this host's pool files ({e}); under RESTACT_ISOLATION=process make it writable on a filesystem where flock works, or point RESTACT_COMPILE_CACHE_DIR at one",
                    root.display()
                ),
            )
        })
    }

    fn make(root: &Path) -> io::Result<Instance> {
        let (slots_root, refused_root) = (root.join("slots"), root.join("refused"));
        mkdir(&slots_root)?;
        mkdir(&refused_root)?;
        sweep(&slots_root, &refused_root);
        let mut raw = [0u8; 16];
        getrandom::fill(&mut raw).map_err(|e| io::Error::other(format!("random source: {e}")))?;
        let id: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let (slots, refused) = (slots_root.join(&id), refused_root.join(&id));
        // Slots first: the sweep walks `slots/` only, so a host that dies between the two still leaves a
        // directory it can find and clear along with its markers.
        mkdir(&slots)?;
        mkdir(&refused)?;
        let alive = OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(slots.join("alive"))?;
        flock(&alive, FlockOperation::NonBlockingLockExclusive).map_err(io::Error::from)?;
        Ok(Instance { id, slots, _alive: alive })
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn slots_dir(&self) -> &Path {
        &self.slots
    }
}

/// Remove the directories of instances whose owner has exited. Only an id-shaped name is considered, its `alive`
/// file must be over a minute old, and its lock must be free; the lock is held while the directories go, so a
/// live host's are never touched. Best effort: an error leaves the directory for the next boot.
fn sweep(slots_root: &Path, refused_root: &Path) {
    let Ok(entries) = std::fs::read_dir(slots_root) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !is_instance_id(&name) {
            continue;
        }
        let dir = e.path();
        let alive = dir.join("alive");
        let old = std::fs::metadata(&alive).or_else(|_| std::fs::metadata(&dir)).and_then(|m| m.modified()).is_ok_and(|t| {
            SystemTime::now().duration_since(t).is_ok_and(|age| age > SWEEP_AGE)
        });
        if !old {
            continue;
        }
        let guard = match OpenOptions::new().write(true).open(&alive) {
            Ok(f) => match flock(&f, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => Some(f),
                Err(_) => continue,
            },
            // No alive file: a directory that never got one and is old.
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            // Unreadable is not dead: leave it for its owner or the operator.
            Err(_) => continue,
        };
        let _ = std::fs::remove_dir_all(refused_root.join(&name));
        let _ = std::fs::remove_dir_all(&dir);
        drop(guard);
    }
}
