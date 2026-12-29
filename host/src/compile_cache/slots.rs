//! ADR-0164 D4: the compile slots of one isolating host, as lock files under its instance directory of the
//! compile-cache root. The kernel frees a dead holder's lock, so a killed process never strands a slot.
//! std opens files close-on-exec, so a compile child inherits none past its exec.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use rustix::fs::{flock, FlockOperation};

/// How often a waiter retries the non-blocking lock.
const POLL: Duration = Duration::from_millis(10);

/// A pool of `compile-<i>.lock` files in one directory.
#[derive(Debug, Clone)]
pub struct SlotFiles {
    dir: PathBuf,
    slots: usize,
}

/// One held slot; dropping it frees the lock.
#[derive(Debug)]
pub struct SlotGuard {
    file: File,
}

/// Unlocks rather than only closing: a child forked before its exec holds a copy of the open file
/// description, and the slot would stay taken until that copy closes.
impl Drop for SlotGuard {
    fn drop(&mut self) {
        let _ = flock(&self.file, FlockOperation::Unlock);
    }
}

impl SlotFiles {
    pub fn new(dir: PathBuf, slots: usize) -> Self {
        SlotFiles { dir, slots: slots.max(1) }
    }

    /// Take a free slot now, or `None`.
    pub fn try_acquire(&self) -> Option<SlotGuard> {
        for i in 0..self.slots {
            let path = self.dir.join(format!("compile-{i}.lock"));
            let file = match OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(&path) {
                Ok(f) => f,
                Err(_) => continue,
            };
            if flock(&file, FlockOperation::NonBlockingLockExclusive).is_ok() {
                return Some(SlotGuard { file });
            }
        }
        None
    }

    /// Poll for a slot until `wait` has passed.
    #[cfg(test)]
    pub fn acquire(&self, wait: Duration) -> Option<SlotGuard> {
        let end = Instant::now() + wait;
        loop {
            if let Some(g) = self.try_acquire() {
                return Some(g);
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            std::thread::sleep(POLL.min(left));
        }
    }

    /// [`Self::acquire`] for async callers.
    pub async fn acquire_async(&self, wait: Duration) -> Option<SlotGuard> {
        let end = Instant::now() + wait;
        loop {
            if let Some(g) = self.try_acquire() {
                return Some(g);
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            tokio::time::sleep(POLL.min(left)).await;
        }
    }
}

#[cfg(test)]
mod lock_tests {
    use super::*;

    #[test]
    fn a_dropped_slot_is_free_while_a_copy_of_its_descriptor_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let slots = SlotFiles::new(dir.path().to_path_buf(), 1);
        let slot = slots.try_acquire().expect("a fresh slot is free");
        // What a child forked before its exec holds: the same open file description.
        let copy = slot.file.try_clone().unwrap();
        assert!(slots.try_acquire().is_none(), "control: a held slot is taken");
        drop(slot);
        assert!(slots.try_acquire().is_some(), "the copy kept the dropped slot");
        drop(copy);
    }
}
