//! ADR-0164 D4: the compile slots an isolation host's parent and workers share, as lock files under one
//! instance directory of the compile-cache root. The kernel frees a dead holder's lock, so a killed worker
//! never strands a slot. std opens files close-on-exec, so a compile child inherits none.
#![allow(dead_code)] // wired to the isolation parent and workers next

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

/// One held slot; dropping it closes the descriptor and so frees the lock.
#[derive(Debug)]
pub struct SlotGuard {
    _file: File,
}

impl SlotFiles {
    pub fn new(dir: PathBuf, slots: usize) -> Self {
        SlotFiles { dir, slots: slots.max(1) }
    }

    pub fn slots(&self) -> usize {
        self.slots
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
                return Some(SlotGuard { _file: file });
            }
        }
        None
    }

    /// Poll for a slot until `wait` has passed.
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
